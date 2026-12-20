# 双语字幕（移植自 Dual Subtitles 字幕扩展）

把工作区里 `dualsub/`（Dual Subtitles for YouTube 整句版 3.7.5）的核心能力移植进
Stream Tube Windows 桌面客户端。扩展是浏览器 DOM 覆盖层 + content script 抓取，
客户端是 Rust + GPUI + libmpv，所以按客户端已有结构重写，而不是照搬代码。

## 功能对照

| 扩展能力 | 客户端实现 | 位置 |
|---|---|---|
| 抓 json3 原始 cue（含词级 `tOffsetMs` 词钟） | 用 `CaptionTrack.json3_url` 直接抓，`parse_json3` 移植（去 `>>` 说话人标记、空白规整、`lastOff`） | `src/player/dualsub.rs` |
| 整句重组（词钟停顿 500ms、句末标点、手动轨不合并、按宽度算字符上限、CJK 系数、超限回退到最大停顿处切） | `compute_sentence_groups` 逐条移植，宽度参考 1100px、字号取原文行字号 | 同上 |
| 滚动 ASR 重叠片段拼接（词级重叠 → 字符级重叠 → 空格规则） | `span_original_text` / `tlang_span_text` | 同上 |
| `tlang` YouTube 自带翻译轨（按事件顺序对齐；条数不等按时间戳 ±1.2s 匹配；整轨回声检测） | `fetch_tlang` / `build_tlang_url` / `adopt` | 同上 |
| `gtx` 免 Key Google 翻译（1.2s 间隔、部分翻译重试一次、网络失败 3 次回退 tlang、回声缓存标记） | `gtx_translate` + `DualState` 任务队列 + 控制器 worker | 同上 + `controller.rs` |
| `byo` 自带 Key（OpenAI 兼容 `/chat/completions`） | `llm_translate`（DeepSeek / OpenAI / Gemini 兼容端点 / 自定义 base URL） | 同上 |
| 译文缺头修复（错位 tlang 先拼整句再退回单条） | `unit_trans`：`Some(false)` 先 `tlang_span_text` 再 `nearest_tcue` | 同上 |
| 残句标点（"。"单独上屏）不覆盖上一句 | `is_stranded_mark` → `Trans::Hold`，保留上一句译文 | 同上 |
| 同语言轨 / 译文回声 → 单行显示；隐藏原文行时译文行承接原文 | `Trans::SameLang` + `show_original` 规则 | 同上 |
| 每句预取 | `next_job`：当前句插队，其余按播放位置向后整轨预取（绕回开头），空闲 60ms 轮询 | 同上 |
| 延迟 / 超时修复 | gtx 单次请求 6 秒超时（原全局 30 秒）、节流 400ms（原 1200ms）、限流指数退避 1.5→15 秒且不丢弃句子、网络失败 2 次即回退 tlang；等待中的句子保留上一句译文，2.5 秒后才清空（不再显示 `…` 气泡） | 同上 |
| 代理 | 设置 → 后端与网络 → 代理 填 `http://127.0.0.1:7897`（Clash），翻译与 YouTube 请求都走它；`gh`/curl 需另设 `HTTPS_PROXY` | `settings.rs` |
| 画面双语覆盖层（原文/译文各自字体、字号、颜色、字重、背景色、背景不透明度；顺序、行距、宽度、圆角、内边距、距底距离） | GPUI 覆盖层 `render_dual_overlay`；字号 10–44，按逻辑像素 1:1 显示，仅在窄窗口（<1600px）缩到 0.7 倍，不再随大窗/全屏放大 | `src/player/view.rs` |
| 侧栏字幕列表（时间码 + 原文 + 译文，点击跳转，跟随当前句） | 播放器右侧面板 `render_subtitle_panel`：固定行高 56px 虚拟滚动，只构建可见窗口 ±2 行（`panel_rows_range`），当前句高亮并自动滚动到视口 35% 处 | `src/ui/pages/watch.rs` |
| CC 旁小箭头菜单 | 播放器 CC 菜单新增「双语字幕」子菜单：启用/引擎/目标语言/整句/字幕列表 | `src/player/view.rs` |
| 设置页（引擎、目标语言、BYO Key、字幕外观与预览） | 设置新增「Bilingual subtitles」分区，含实时预览 | `src/ui/pages/settings.rs` |
| 设置键与热更新 | `Settings` 新增 `dual_*` 字段（serde default，旧配置自动兼容） | `src/store.rs` |
| 44 种界面语言 | 客户端 15 个语言包同步新增 49 个键（zh-CN / zh-TW 翻译，其余回退英文）；zh-CN 全量重译润色（1034 条，统一“你”、修正误译与英文残留） | `src/i18n/locales/*.json` |

## 没有照搬的部分（以及原因）

- **朗读（TTS）/ 总结 / SRT 导出**：扩展的朗读与总结依赖浏览器 `speechSynthesis` / BYO Key，
  客户端已有 yt-dlp 字幕导出；这版只做「显示层」。
- **画面内浮动列表 + 拖拽定位**：客户端已有右侧面板与章节面板同款布局，位置用设置里的
  「距底部距离 %」调节；拖拽手柄在 GPUI 里需要额外命中测试层，暂未做。
- **popup / sidePanel 双入口**：客户端没有浏览器弹窗，入口收敛为「CC 菜单 + 设置页」。
- **非 Windows 客户端与打包**：已移除 `Android/`、`packaging/linux`、`flake.*`、`userscript/`、Linux/Android/release workflow、上游截图与 CONTRIBUTING；仅保留 `windows.yml`。

## 使用

1. 设置 → **Bilingual subtitles** → 打开「Enable bilingual subtitles」（会自动打开 CC）。
2. 引擎默认 `Auto`：先试 YouTube 翻译轨，失败回落 Google 翻译；国内网络建议直接选
   `Google Translate` 或填自带 Key（DeepSeek 默认 `https://api.deepseek.com/v1` + `deepseek-chat`）。
3. 目标语言默认简体中文（`zh-CN`），可在设置或播放器 CC → 双语字幕里切换。
4. 打开「Subtitle list panel」后，播放器右侧出现字幕列表；点击任意行跳转。
5. 字幕样式全部在设置页实时预览；「Reset subtitle style」恢复默认。

## 代码地图

```
src/player/dualsub.rs    纯逻辑 + 运行时状态（解析/断句/拼接/翻译/任务/面板行）+ 20 个单测
src/player/controller.rs Player 持有 DualState；start_dual / ensure_dual_worker / retry_tlang
src/player/view.rs       render_dual_overlay + CC 菜单双语字幕子菜单
src/ui/pages/watch.rs    render_subtitle_panel（右侧字幕列表）
src/ui/pages/settings.rs Section::Subtitles + dual_preview
src/store.rs             Settings 新增 dual_* 字段与默认值
src/i18n/locales/*.json  15 个语言包各 +49 键
```

## 验证与云端构建

> 本机交付时没有 MSVC 构建环境，改用 Rust 1.100.1 GNU 工具链验证：
> 整包 `cargo check` 通过（只剩仓库原有的 `is_watched` 未使用警告）；
> `dualsub.rs` 的 20 个单测在独立桩工程里全部通过；
> 15 个语言包的键数（1033）与占位符一致性已按 `i18n.rs` 测试规则校验。

### GitHub Actions（Windows release 构建）

仓库：<https://github.com/yhgeo/streamtube-dualsub>（公开，fork 自上游 + 双语字幕提交）。
上游自带的 `.github/workflows/windows.yml` 直接可用，本次追加了两个输入：

| 触发 | 行为 |
|---|---|
| push 到 `main` | `cargo build --release --locked` + `cargo test --release --locked`（不打包） |
| Actions → Windows build → Run workflow，`package=true` | 额外下载 libmpv、编译 Vulkan loader、Inno Setup 安装包 + 便携 zip，上传 `windows-x64` artifact |
| 同上，再加 `tests=false` | 跳过 `cargo test`，只构建 + 打包（返工最快） |

实测耗时（2026-12-20，windows-latest 4 vCPU）：

| 场景 | 耗时 |
|---|---|
| 首次冷缓存（Build+Test+Package） | 28 分钟（Build 21 分、Test 5 分、打包 2 分） |
| 二次构建，rust-cache 命中 | 14.5 分钟（Build 6.5 分、Test 5 分、其余 2.5 分） |
| `tests=false` 只打包 | 实际执行约 8 分钟（Build 5.5 分、打包 2.5 分） |

本机下载产物（`streamtube/dist/`）：
- `StreamTube-1.0.7-setup.exe`（44 MB，安装包）
- `StreamTube-1.0.7-windows-x64.zip`（63 MB，便携版）
- `StreamTube-1.0.7-windows-x64/`（已解压，直接运行 `streamtube.exe`）

下载 artifact 走代理（Clash 端口 7897）：`gh` 默认不读系统代理，需要
`export HTTPS_PROXY=http://127.0.0.1:7897 HTTP_PROXY=http://127.0.0.1:7897`。

### 本机工具链（D 盘，不占 C 盘）

`D:\Tools\streamtube-build\`：
- `rustenv\r3`、`rustenv\c3`、`rustenv\cargo\bin`：Rust 1.100.1 `x86_64-pc-windows-gnu`
  （MinGW gcc 链接，不依赖 MSVC）——能 `cargo check` / `cargo test`（纯逻辑单测）；
  整包 release 构建会卡在 `gpui-pre-windows` 的 build.rs（缺 Windows SDK 的 `fxc.exe`
  着色器编译器），所以正式 exe 一律走 GitHub Actions 的 MSVC 构建，本地不再编译。
- `st-target`：整包 `cargo check` 的 target 缓存
- `dualtest`：`dualsub.rs` 的独立单测桩工程

```bash
# 本机增量检查（首次 7 分钟，之后几秒）
cd "D:/.Project-FJUT/WorkBuddy/Youtube双语字幕/streamtube"
export RUSTUP_HOME=/d/Tools/streamtube-build/rustenv/r3
export CARGO_HOME=/d/Tools/streamtube-build/rustenv/c3
export CARGO_TARGET_DIR=/d/Tools/streamtube-build/st-target
export PATH="/d/Tools/streamtube-build/rustenv/cargo/bin:$PATH"
cargo check --message-format short
```
