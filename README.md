# 多书源小说下载器

在本机浏览器中导入「阅读」3.x 文字书源，按书名搜索或粘贴作品链接，预览目录后选择章节范围。支持断点续传，可导出 TXT、分章 TXT、EPUB 和 PDF。

这是基于 [zhongbai2333/Tomato-Novel-Downloader v2.5.2](https://github.com/zhongbai2333/Tomato-Novel-Downloader/tree/34b346599d0348c59af3e4e383cca89144d19cc4) 开发的独立分支。多书源管理在 Web 界面中提供。此分支已关闭上游自动更新。

## Windows 快速开始

1. 从 GitHub Actions 的 **Package Windows x64** 工作流下载 `Tomato-Sources-Windows-x64`，完整解压到可写目录。请保留其中的 `upstream/` 和 `renderer/` 文件夹。使用源代码时，先按[构建说明](MAINTAINING.md)编译并安装所需组件。
2. 双击 **启动多书源下载器.cmd**，保留命令窗口。浏览器会打开[本机书源管理页](http://127.0.0.1:18423/#sources)。
3. 点击 **导入离线示例**，进入搜索页搜索「夜航小记」。预览目录，选择第 1 到 2 章，确认下载。这个示例可在没有外部书源时验证导入、搜索与导出。
4. 打开 **下载库** 或查看 `books/`。使用自己的书源时，在 **书源管理** 导入可信的 JSON 文件、文本或 HTTPS 链接。

## 平台与组件

| 来源 | 使用条件 |
| --- | --- |
| 番茄小说 | Windows x64 构建包已包含经校验的[上游 v2.5.2 组件](https://github.com/zhongbai2333/Tomato-Novel-Downloader/releases/tag/v2.5.2)。保留默认的“使用官方 API”即可搜索和下载，无需填写第三方接口。 |
| 七猫中文网 | 导入与官网匹配的文字书源，选择官网公开的免费章节。 |
| 书旗小说 | 导入适配官网阅读页的书源。公开正文由 Windows x64 的 WebView2 组件加载，跳过目录标记为 VIP 的章节。 |
| 其他文字站点 | 支持常用 CSS、简单 JSONPath、正则替换和分页规则。导入的脚本不会执行。 |

仓库附带[离线演示](examples/offline-demo.json)和[中文维基文库](examples/wikisource-zh-classics.json)两个示例。七猫、书旗等站点的实际规则需自行导入。各平台的组件位置、兼容范围和限流处理见[多书源使用说明](docs/多书源使用说明.md)。

## 本地数据

`data/` 保存配置、书源和日志，`books/` 保存导出文件和续传数据。备份时请保留这两个目录。提交问题时请移除个人路径、请求头、Cookie 和阅读记录。只保存有权下载的内容，遵守来源站点的访问限制。

## 来源与许可

感谢 [zhongbai2333 的 Rust 项目](https://github.com/zhongbai2333/Tomato-Novel-Downloader) 和 [Dlmily 的早期项目](https://github.com/Dlmily/Tomato-Novel-Downloader-Lite)。项目保留原有 [MIT 许可](LICENSE)。另见 [msedge-tts 许可](third-party/msedge-tts-LICENSE.txt) 和 [WebView2 SDK 许可](renderer/LICENSE.txt)。
