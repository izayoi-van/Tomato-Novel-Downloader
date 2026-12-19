# 维护与构建

## 主程序

使用支持 Rust 2024 edition 的稳定工具链。CI 使用 Rust 1.100.1。Windows x64 还需要 Visual Studio C++ 构建工具和 Windows SDK。下列命令在仓库根目录执行。

```powershell
cargo test --locked
cargo build --release --locked
Copy-Item -LiteralPath .\target\release\tomato-novel-downloader.exe -Destination .\tomato-novel-downloader.exe
```

替换已有程序前请退出正在运行的下载器。Windows 启动脚本在根目录查找主程序。也可直接运行 `cargo run --locked -- --server` 测试 Web 界面，此时注意工作目录和数据目录可能与启动脚本不同。

- `Cargo.toml` 使用公开依赖，默认启用 TTS 和剪贴板功能。保留 `Cargo_no_official.toml` 供旧构建流程使用，调整依赖或版本时请同步两个清单和锁文件。
- 精简构建可用 `cargo build --locked --no-default-features --features no-official-api`。此分支不包含原项目的私有 Cargo 依赖。
- 番茄和书旗的 Windows 组件独立于 Rust 编译。离线示例和一般文字书源不需要这些组件。番茄程序的位置和校验值见[使用说明](docs/多书源使用说明.md)。

## 书旗阅读组件

在 Windows x64 上安装 Microsoft Edge WebView2 运行时，准备系统自带的 Windows PowerShell、.NET Framework 4.x 编译器和 [Microsoft.Web.WebView2 1.0.4402.50](https://www.nuget.org/packages/Microsoft.Web.WebView2/1.0.4402.50)。将 NuGet 包内的下列三个文件直接放到项目根目录的 `renderer/` 中。

| 包内位置 | 文件 |
| --- | --- |
| `lib/net462/` | `Microsoft.Web.WebView2.Core.dll`、`Microsoft.Web.WebView2.WinForms.dll` |
| `build/native/x64/` | `WebView2Loader.dll` |

执行 `./scripts/Build-ShuqiReader.ps1`。脚本会核验三个 DLL 的微软签名，并将 `scripts/ShuqiReader.cs` 编译为 `renderer/ShuqiReader.exe`。分发时保留组件、DLL 和 `renderer/LICENSE.txt`。如更新 SDK，请同步 `.github/workflows/build-rust.yml` 的版本、校验值和路径。

## 本地检查

```sh
cargo fmt --all -- --check
cargo test --locked
cargo test --locked --no-default-features --features no-official-api
node --check src/ui/web/templates/app.js
node --test scripts/web-base-path.test.cjs
```

安装 Node.js、Rustfmt 和 Clippy 后，可使用 PowerShell 的 `./scripts/maintain.ps1` 或 Bash 的 `bash scripts/maintain.sh` 执行检查和重复依赖分析。换行策略由 `.gitattributes` 管理。

新增书源规则时，优先在 `src/sources/tests.rs` 添加离线用例。两个 `examples/` 文件由 Rust 在编译时嵌入。改动导出流程时请同时检查分章范围、续传和同名作品的文件处理。用独立目录测试，勿提交真实书库或带有账户信息的请求。

## 自动化

- `quality.yml` 在向 main、dev 推送或提交合并请求时运行，也支持手动触发。覆盖 Windows、Linux 上的 Rust 测试及 Web 脚本检查。
- `build-rust.yml` 仅由手动操作或推送 `v*` 标签触发。生成的 `Tomato-Sources-Windows-x64` 构建包保留 14 天，包含番茄、书旗组件和示例。工作流不发布 Release，也不推送到仓库。
- 打包时从上游公开的 GitHub Release 下载指定版本的番茄程序，在构建包的 `upstream/` 目录内校验 SHA-256。下载失败、校验失败或与主程序要求不符时，工作流会停止上传。升级组件时请核对发布文件，同步更新 `src/download/official_bridge.rs`、`.github/workflows/build-rust.yml` 和使用说明。无需提交 EXE 或设置私有仓库密钥。
- Docker 用户可用 `docker build -f Dockerfile.webui -t tomato-sources .` 或选择 `Dockerfile.webui.musl`。两个构建都只使用公开依赖。测试时可执行 `docker run --rm -p 127.0.0.1:18423:18423 tomato-sources`，需要持久化时单独挂载书库和配置目录。Linux 容器没有 Windows 专用的阅读组件。

## 发布前

保留上游署名及第三方许可，核对文件清单。配置、个人书源、实测记录、下载文件和本地备份只留在本机。提交信息使用英文，说明改动的行为和原因。
