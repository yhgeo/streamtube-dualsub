# Stream Tube（Windows 客户端 · 双语字幕版）

YouTube 桌面客户端（Rust + GPUI + libmpv），基于上游
[Avaneesh-Inamdar/Stream-Tube-Desktop](https://github.com/Avaneesh-Inamdar/Stream-Tube-Desktop) 1.0.7
（MIT），只保留 Windows 客户端，并移植了「Dual Subtitles」字幕扩展的整句双语字幕。

- 仓库：<https://github.com/yhgeo/streamtube-dualsub>
- 双语字幕移植说明：[`docs/BILINGUAL_SUBTITLES.md`](docs/BILINGUAL_SUBTITLES.md)
- 弹幕翻译 + 实时语音识别方案稿：[`docs/DANMAKU_ASR_PLAN.md`](docs/DANMAKU_ASR_PLAN.md)

## 双语字幕

- 在 YouTube 字幕轨之上重建整句，原文 + 译文两行显示在画面上，可分别设置字体、字号（10–44）、颜色、字重、背景、顺序、行距、宽度、圆角、内边距、距底距离。
- 翻译引擎：`Auto`（优先 YouTube 自带翻译轨，失败回落 Google 翻译）、`YouTube 翻译字幕轨`、`Google 翻译`（免 Key）、`自带 API Key`（OpenAI 兼容接口，默认 DeepSeek）。
- 右侧字幕列表面板：时间码 + 原文 + 译文，点击跳转，跟随当前句（固定行高虚拟滚动，长视频不卡）。
- 入口：设置 → **Bilingual subtitles**；播放器 CC 菜单 → **双语字幕**。
- **代理**：客户端请求只走设置里的代理。设置 → **后端与网络** → **代理** 填
  `http://127.0.0.1:7897`（Clash）或其它可用代理，Google 翻译与 YouTube 请求才会走代理。

## 弹幕（直播 + 回放）

- 设置 → **Danmaku**：启用弹幕、翻译弹幕、显示模式（仅译文 / 原文+译文 / 仅原文）、字号、不透明度、速度、区域、同屏上限、每秒上限、显示用户名。
- 直播复用现有聊天轮询（`live_chat/get_live_chat`）；回放走 `live_chat/get_live_chat_replay`，按 `videoOffsetTimeMsec` 与播放时钟同步，60 秒预取窗口，seek 自动重置。
- 翻译复用「双语字幕」的引擎与目标语言：gtx 批量（10 行/编号协议，失败逐条回退）或自带 API Key；未译时直播门控 500ms 后放原文，回放提前翻译；LRU 内存缓存（`trans_cache`）+ 同文本去重。
- 画面层：滚动弹幕（轨道分配 + 密度/同屏上限，单行不换行）与 Super Chat 顶部固定（6 秒）；默认速度 0.12 屏宽/秒（设置里 50%–150% 可调）。
- 播放器下方信息按钮（i）：打开「翻译状态」面板，显示字幕与弹幕各自的引擎、目标语言、已翻译/缓存/进行中/失败数量、弹幕来源与等待队列。
- 弹幕词表：移植 DanMage 的 381 条高频词/梗/游戏术语，命中直取译文不发请求；设置 → Danmaku → Blocked words 可按关键词过滤（逗号分隔）。
- 播放客户端「自动」：visionOS 单次 HLS 请求先跑，700ms 内没结果就并行启动 yt-dlp，先返回可播结果的胜出；两者都失败才走 TV/iOS/Android/Android VR 兜底链。

## 本地翻译模型（离线）

- 翻译引擎选 **Local models (offline)**（字幕与弹幕共用）：Opus-MT（Marian）int8 ONNX，ONNX Runtime 推理，断网可用。
- 模型**不随客户端分发**：安装包只带 `onnxruntime.dll`（12 MB，动态加载）。设置 → 后端与网络 → **Local models folder** 自定义模型目录；留空优先级为 `STREAMTUBE_MODELS_DIR` 环境变量 > 便携模式 exe 同级 `models\` > `%LOCALAPPDATA%\StreamTube\models`。
- 目录结构：`<models_dir>\opus-mt-en-zh\{encoder.onnx, decoder.onnx, tokenizer.json, config.json, manifest.json}`；文件夹名 `*-<src>-<tgt>` 自动识别语言对，其它语言对（如 ja→zh、ko→zh）放入兼容的 Opus-MT ONNX 目录即可。
- 设置页「Local models」行显示已检测模型，点 **Download English → Chinese model (110 MB)** 可在线下载英译中模型（走应用代理）。
- 实测（mttest 独立验证，ONNX Runtime 1.22.0，CPU 4 线程）：一句 8 词英文 → 中文约 0.24 秒；短弹幕通常 0.1–0.3 秒。

## 构建（GitHub Actions，Windows MSVC）

仓库自带 `.github/workflows/windows.yml`：

| 触发 | 行为 |
|---|---|
| push 到 `main` | `cargo build --release --locked` + `cargo test --release --locked`（不打包） |
| Actions → Windows build → Run workflow，`package=true` | 额外下载 libmpv、编译 Vulkan loader、生成安装包与便携 zip，上传 `windows-x64` artifact |
| 同上，再加 `tests=false` | 跳过 `cargo test`，只构建 + 打包（返工最快，约 8 分钟） |

```bash
gh workflow run "Windows build" -R yhgeo/streamtube-dualsub -f package=true -f tests=false
```

产物：`StreamTube-<version>-setup.exe`（Inno Setup 安装包）与
`StreamTube-<version>-windows-x64.zip`（便携版，含 `streamtube.exe`、`libmpv-2.dll`、`vulkan/`）。
本地构建产物在 `dist/`（已 gitignore）。

## 目录结构

```
streamtube/
├─ .github/workflows/windows.yml   Windows 构建 / 打包
├─ assets/                         图标、资源、accent 图标
├─ docs/BILINGUAL_SUBTITLES.md     双语字幕移植说明（功能对照、用法、验证）
├─ installer/streamtube.iss        Inno Setup 脚本
├─ src/
│  ├─ player/dualsub.rs            ★ 双语字幕核心（解析/断句/拼接/翻译/任务/面板行）+ 单测
│  ├─ player/controller.rs         DualState、翻译 worker、字幕轨加载
│  ├─ player/view.rs               双语覆盖层、CC 菜单
│  ├─ ui/pages/watch.rs            右侧字幕列表（虚拟滚动）
│  ├─ ui/pages/settings.rs         设置 → Bilingual subtitles
│  ├─ i18n/locales/                15 个语言包（zh-CN 全量润色）
│  └─ ...                          客户端其余模块
├─ tools/accent_icons.py           强调色图标生成脚本
├─ vendor/                         GPUI 补丁（构建必需）
├─ build.rs / Cargo.toml / Cargo.lock / LICENSE
└─ dist/                           本地构建产物（不入库）
```

已移除非 Windows 内容：Android 工程、Linux/macOS 打包与 workflow、Nix flake、浏览器 userscript、
上游截图与贡献指南。

## 本机工具链（仅用于检查，不产出正式包）

`D:\Tools\streamtube-build\` 下保留了 Rust 1.100.1 `x86_64-pc-windows-gnu` 与 `cargo check` 缓存
（`rustenv\`、`st-target\`），可用于几秒的增量类型检查；整包 release 构建依赖 Windows SDK 的
`fxc.exe`（着色器编译器），本机没有，正式 exe 一律由 GitHub Actions 的 MSVC 构建产出。
