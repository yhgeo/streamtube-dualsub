# Stream Tube · Windows 双语字幕 / 弹幕翻译客户端

YouTube Windows 桌面客户端（Rust + GPUI + libmpv），基于上游
[Avaneesh-Inamdar/Stream-Tube-Desktop](https://github.com/Avaneesh-Inamdar/Stream-Tube-Desktop) 1.0.7（MIT），
仅保留 Windows 客户端，并移植了「Dual Subtitles」整句双语字幕与「DanMage」弹幕翻译，支持离线本地翻译模型。

- 仓库：<https://github.com/yhgeo/streamtube-windows>
- 文档：[双语字幕](docs/BILINGUAL_SUBTITLES.md) · [弹幕 / ASR 方案](docs/DANMAKU_ASR_PLAN.md) · [本地模型教程](docs/LOCAL_MODELS.md)

## 功能

### 双语字幕
- 在 YouTube 字幕轨上重建整句，原文 + 译文两行覆盖在画面上；字体、字号 10–44、颜色、字重、背景、顺序、行距、宽度、圆角、内边距、距底距离均可调。
- 翻译引擎（字幕、弹幕**分别设置**）：`自动（YouTube 翻译轨 → Google 翻译）`、`YouTube 翻译字幕轨`、`Google 翻译`、`自带 API Key（OpenAI 兼容，如 DeepSeek / 本机 Ollama）`、`本地模型（离线）`。
- 右侧字幕列表：时间码 + 原文 + 译文，点击跳转，跟随当前句（固定行高虚拟滚动，长视频不卡）。

### 弹幕（直播 + 直播回放）
- 直播复用 `live_chat/get_live_chat` 轮询；回放走 `live_chat/get_live_chat_replay`，按 `videoOffsetTimeMsec` 与播放时钟同步，60 秒预取，seek 自动重置。
- 滚动 / Super Chat 顶部固定；轨道分配、同屏上限、每秒上限、字号、不透明度、速度 50–150%、区域、显示用户名、屏蔽词、显示模式（仅译文 / 原文+译文 / 仅原文）。
- 弹幕翻译：381 条高频词/梗词表（零请求）→ 本地模型或 Google 翻译批量（10 条/编号协议）或自带 API Key；直播 1.2 秒（本地）/ 0.5 秒（云端）门控，回放提前批量翻译；同文本去重 + 当前视频内存缓存。
- 播放器下方 **i** 按钮：翻译状态面板（字幕/弹幕各自的引擎、目标语言、已翻译、缓存、进行中、失败、弹幕来源、等待队列、接下来 30 秒已译/总数、屏上数量）。

### 本地翻译模型（离线）
- Opus-MT（Marian）int8 ONNX + ONNX Runtime 1.22（`onnxruntime.dll` 随包，动态加载），模型**不随客户端分发**，放在自定义文件夹。
- 设置 → 后端与网络 → **Local models folder** 系统弹窗选择目录；**Download English → Chinese model (110 MB)** 一键下载英译中模型。
- 详见教程：[`docs/LOCAL_MODELS.md`](docs/LOCAL_MODELS.md)。

### 其他
- 代理（Clash `http://127.0.0.1:7897` 等）覆盖网页、播放、缩略图、翻译与模型下载。
- 播放客户端「自动」：visionOS HLS 先跑 700ms，未回则并行启动 yt-dlp，先返回可播结果者胜出；两者都失败才走 TV/iOS/Android/Android VR 兜底。
- 直播支持 HLS（本地代理、30 秒缓存、断流自动重连）。

## 安装 / 使用

从 Actions 产物或 `dist/` 获取：
- `StreamTube-1.0.7-setup.exe`（Inno Setup 安装包）
- `StreamTube-1.0.7-windows-x64.zip`（便携版：`streamtube.exe`、`libmpv-2.dll`、`onnxruntime.dll`、`vulkan/`）

首次使用建议：设置 → 后端与网络 → 代理填 `http://127.0.0.1:7897`（或其它可用代理）；
双语字幕与弹幕各自选引擎；弹幕量大时弹幕选「Local models (offline)」，按教程下载模型。

## 构建（GitHub Actions，Windows MSVC）

`.github/workflows/windows.yml`：

| 触发 | 行为 |
|---|---|
| push 到 `main` | `cargo build --release --locked` + `cargo test --release --locked`（不打包） |
| Actions → Windows build → Run workflow，`package=true` | 下载 libmpv、编译 Vulkan loader、下载固定 SHA-256 的 ONNX Runtime、生成安装包与便携 zip，上传 `windows-x64` artifact |
| 再加 `tests=false` | 跳过测试，只构建 + 打包（返工最快） |

```bash
gh workflow run "Windows build" -R yhgeo/streamtube-windows -f package=true -f tests=false
```

## 目录结构

```
streamtube/
├─ .github/workflows/windows.yml   Windows 构建 / 打包
├─ assets/                         图标、资源
├─ docs/
│  ├─ BILINGUAL_SUBTITLES.md       双语字幕移植说明
│  ├─ DANMAKU_ASR_PLAN.md          弹幕 / 本地模型 / ASR 方案
│  └─ LOCAL_MODELS.md              本地翻译模型教程
├─ installer/streamtube.iss        Inno Setup 脚本
├─ src/
│  ├─ player/dualsub.rs            双语字幕核心 + 单测
│  ├─ player/danmaku.rs            弹幕状态机（轨道/门控/缓存/预取）+ 单测
│  ├─ player/danmaku_dict.rs       381 条弹幕词表
│  ├─ player/local_mt.rs           本地 Opus-MT ONNX 引擎 + 模型扫描/下载
│  ├─ player/controller.rs         播放器、翻译 worker、弹幕抓取
│  ├─ player/view.rs               覆盖层、控件、翻译状态面板
│  ├─ ui/pages/watch.rs            右侧字幕列表（虚拟滚动）
│  ├─ ui/pages/settings.rs         设置（字幕 / 弹幕 / 本地模型 / 网络）
│  ├─ api/innertube.rs             直播聊天 / 回放 / 流解析
│  └─ i18n/locales/                15 个语言包（1075 键，zh-CN 全量润色）
├─ tools/accent_icons.py           强调色图标生成脚本
├─ vendor/                         GPUI 补丁（构建必需）
├─ build.rs / Cargo.toml / Cargo.lock / LICENSE
└─ dist/                           本地构建产物（不入库）
```

已移除非 Windows 内容：Android 工程、Linux/macOS 打包与 workflow、Nix flake、浏览器 userscript、上游截图与贡献指南。

## 致谢与许可

- 上游：[Avaneesh-Inamdar/Stream-Tube-Desktop](https://github.com/Avaneesh-Inamdar/Stream-Tube-Desktop)（MIT）
- 字幕逻辑移植自 Dual Subtitles 浏览器扩展；弹幕词表与翻译链路参考 [DanMage](https://github.com/teststaybaka/danmage)（GPL-3.0）
- 本地模型：[Helsinki-NLP/Opus-MT](https://github.com/Helsinki-NLP/Opus-MT)（模型 CC-BY-4.0），ONNX 导出来自 `Xenova/opus-mt-en-zh`；推理运行时 [onnxruntime](https://github.com/microsoft/onnxruntime)（MIT）
- 本项目代码遵循仓库内 `LICENSE`（MIT）。
