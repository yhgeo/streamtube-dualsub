# 弹幕翻译 + 实时语音识别（ASR）方案

> 状态：**P1 回放弹幕 / P2 弹幕翻译（gtx 批量 + BYO）/ P4 直播弹幕已实施**（2026-12-21，提交见仓库历史）；381 条词表、屏蔽词 UI、P3 本地翻译模型（Opus-MT int8 ONNX + 外置自定义模型目录 + onnxruntime.dll 随包）已实施；HY-MT1.5 仍可通过 BYO 填本机 Ollama 使用；P5 ASR 仍待做。对应需求：
> 1) 把 `danmage-src/`（DanMage 弹幕扩展本地分叉 6.4.0）的弹幕与翻译能力搬进 Stream Tube Windows 客户端，重点是**直播与直播回放**；
> 2) 原扩展依赖的 Edge/Chrome 内置 `Translator` 本地小模型在独立客户端能否使用、是否最佳；
> 3) 下一步：音频识别（ASR）+ 翻译，用于无字幕的实时直播。

---

## 1. 结论先行

| 问题 | 结论 |
|---|---|
| 弹幕数据从哪来 | 客户端已有 `innertube::live_chat()`（直播轮询）与聊天面板；**直播弹幕直接复用现有 `ChatMessage` 流**。缺的只有**回放**：`get_live_chat_replay` + `playerOffsetMs`，按播放器时钟调度。 |
| 弹幕怎么画 | 新增 GPUI 覆盖层（与双语字幕同一套坐标/缩放），滚动/顶部/底部三模式 + 轨道分配；同屏上限 + canvas 预排版，避免几千 div 每帧重排。 |
| 弹幕怎么译 | 复用双语字幕的翻译框架，扩展为**统一翻译队列**：词表（381 条）→ 本地模型 → gtx 批量（10 行/请求）→ BYO LLM；LRU + SQLite 持久缓存；直播无预取用「未译先藏、500ms 放原文」门控，回放有未来窗口提前批量译。 |
| Edge 内置翻译模型还能用吗 | **独立 Win32 客户端不能直接调用**。`Translator` / `LanguageDetector` 是浏览器 Web API，模型与运行时由 Edge/Chrome 自己下载、激活、管理，没有本地 IPC/服务接口；WebView2 也不保证暴露该 API，且依赖用户手势激活模型，不稳定。 |
| 最佳本地替代 | 三层：① 词表命中（0ms）；② 专用轻量 MT 模型：**Opus-MT / Marian int8（en/ja/ko→zh，每个 40–80 MB，ONNX Runtime，CPU 20–80 ms/句）** 作为默认；③ 可选高质量档：**HY-MT1.5-1.8B GGUF Q4（约 1.0–1.1 GB，llama.cpp，CPU/GPU 150–600 ms/句，33 语言、术语干预、上下文）**；④ 本机已有 Ollama / LM Studio / Foundry Local 时直接走 OpenAI 兼容端点（现有 BYO 引擎已可用，补一个「自动探测本机服务」即可）。 |
| ASR 实时直播框架 | WASAPI loopback 抓播放音频（可按进程过滤）→ 16k 单声道环形缓冲 → Silero VAD 断句 → 流式 ASR（sherpa-onnx 流式 zipformer 中英双语，CPU 实时；或 whisper-rs / faster-whisper 段级 1.5–3 s）→ 假设稳定器 → 与弹幕共用翻译队列 → 字幕/弹幕覆盖层。端到端 1–2 s（流式本地）。 |

---

## 2. 现有基础（不用重造的部分）

| 已有 | 位置 | 复用方式 |
|---|---|---|
| `innertube::live_chat(token)` 轮询、`ChatBatch`、`ChatMessage{id, author, author_photo, text, role, verified, paid}` | `src/api/innertube.rs`、`src/api/types.rs` | 直播弹幕/聊天共用；弹幕层订阅同一条流 |
| `watch_next` 解析 `liveChatRenderer` → `live_chat: Option<(top_tok, all_tok)>` | `src/api/innertube.rs:1312` | 目前过滤 `isReplay=true`；回放只需改为同时接受并保存 replay continuation |
| 聊天面板（Top/All 切换、滚动、发消息） | `src/ui/pages/watch.rs` `start_chat` / `render_chat` | 保留；弹幕开关独立，可与聊天面板同开 |
| 双语字幕翻译队列、gtx/BYO、整句分组、覆盖层 | `src/player/dualsub.rs`、`controller.rs`、`view.rs` | 抽出 `Translator` 抽象与任务队列，字幕与弹幕共用 |
| 设置页分区、i18n（15 包 1034 键） | `src/ui/pages/settings.rs`、`src/i18n/locales/` | 新增「弹幕」「翻译引擎（本地模型）」分区与键 |

---

## 3. 弹幕数据层

### 3.1 直播（已有，小修）

- 端点：`POST https://www.youtube.com/youtubei/v1/live_chat/get_live_chat?key=<INNERTUBE_API_KEY>`，body `{context, continuation}`；响应 `continuationContents.liveChatContinuation.{actions, continuations, timeoutMs}`。
- 现有实现用 `ggEMCAQY → ggEMCAEY` 字符串替换拿 All 频道，**脆**；改为从 `ytInitialData … liveChatRenderer.header.liveChatHeaderRenderer.viewSelector.sortFilterSubMenuRenderer.subMenuItems[].continuation.reloadContinuationData.continuation` 直接取 Top/All 两个 token（`chat-downloader` 的做法）。
- 消息类型扩展：目前只解析 `liveChatTextMessageRenderer` / `liveChatPaidMessageRenderer`；弹幕还需要 `liveChatMembershipItemRenderer`（会员）、`liveChatPaidStickerRenderer`（Super Sticker）、`liveChatSponsorshipsGiftPurchaseAnnouncementRenderer`（礼物）→ 统一为 `DanmakuItem{kind, author, color, text, amount, ts_ms}`；`removeChatItemAction` / 删除标记忽略即可。

### 3.2 回放（新增）

- `watch_next` 接受 `liveChatRenderer.isReplay == true`，保存 `replay_token = continuations[0].reloadContinuationData.continuation`。
- 首次：`GET https://www.youtube.com/live_chat_replay?continuation=<token>&playerOffsetMs=<ms>`（或 `live_chat_replay` 页面正则取 `ytInitialData`），后续 `POST /youtubei/v1/live_chat/get_live_chat_replay?key=…`，body：
  ```json
  { "context": {...}, "continuation": "<next>", "currentPlayerState": { "playerOffsetMs": 123456 } }
  ```
- 响应 `actions[].replayChatItemAction`：`videoOffsetTimeMsec` 是该弹幕在视频里的时间，`actions[0]` 才是真正的 `addChatItemAction`；按 `videoOffsetTimeMsec` 入队。
- **调度**：维护按 `ts_ms` 升序的 `VecDeque<DanmakuItem>` + `prefetch_until`（当前播放位置 + 60 s）。每 200 ms 拉一批直到覆盖窗口；播放时钟 `time-pos` 推进时弹出 `ts_ms <= now` 的条目送渲染层；**seek 时**清空队列、游标重置、带新 `playerOffsetMs` 重新拉取（服务端会从该偏移附近返回）。
- 回放天然有提前量：进队列时立即批量翻译（编号协议 10–20 条/请求，或本地模型 batch），到达播放时刻译文已就绪，无门控闪烁。

---

## 4. 弹幕渲染层（GPUI）

新增 `src/player/danmaku.rs`（状态/轨道/时钟）+ `view.rs::render_danmaku_overlay`（绘制），与双语字幕分层：**弹幕层在字幕层之上/之下可配置**，默认弹幕在字幕上方区域，字幕在底部。

- 三种模式（对齐 DanMage）：`scroll`（右→左）、`top`（顶部固定 3–5 s）、`bottom`（底部固定）；Super Chat / 会员置顶走 `top` 高亮停留（按金额 5–15 s）。
- 轨道分配：`tracks[N]`，每条记录「上一弹幕尾部离开右边界的时间」，新弹幕选最早空闲轨道；无空闲则丢弃（超密度保护）。
- 外观参数（移植 DanMage 显示设置）：字号、速度（px/s 或屏幕宽/秒）、不透明度、描边/阴影、显示区域（顶部 25/50/75/100%）、同屏上限（默认 30）、密度上限（条/秒）、显示用户名、仅译文/原文+译文/仅原文、屏蔽词、屏蔽用户、彩色昵称。
- 性能：
  - 每帧移动由弹幕自身时钟驱动：PlayerView 在播放时已有帧循环（time-pos），只对可见弹幕更新 `left`（或 canvas `translate`）。
  - 同屏上限 30–40 条；每条预排版（GPUI `ShapedLine` 缓存，文本+字号变化才重排）。
  - 首选 `canvas()` 自绘（`paint_text`/quad 描边），避免几十个 div 每帧重排；若先用 div 实现，也必须固定宽高 + `will-change` 类优化不可用，靠上限压住。
- 与播放器交互：全屏/影院/迷你播放器/画中画同步显示；音频模式不显示；设置里独立开关；快捷键（如 `D`）切换弹幕。

---

## 5. 翻译管线（字幕与弹幕共用）

```
文本 → 归一化（去表情/短码/纯符号跳过）→ 语言识别（启发式：假名/谚文/CJK/西里尔/拉丁 + 置信度）
     → 词表 381 条（0 ms）
     → LRU 内存缓存（2500）+ SQLite 持久缓存（按 (src,tgt,text) 命中）
     → 本地引擎（可选）：Opus-MT int8 / HY-MT1.5-1.8B / 本机 Ollama
     → gtx 批量（10 行/请求，2 lane × 600 ms，约 600–1000 条/分钟）
     → BYO OpenAI 兼容（DeepSeek 等）
     → 全失败：原文（弹幕照常显示）
```

- 移植 `danmage-src` 的 `translate_dict.ts`（381 条高频弹幕/梗/游戏术语）与语言识别白名单（`SUPPORTED_DETECTED`、置信度 ≥ 0.75）。
- **批量协议**：把 200–400 ms 窗口内待译弹幕编号 `1|…\n2|…` 合并一次请求，解析失败再逐条回退；gtx 与 LLM 共用。
- **直播门控**（DanMage 做法）：译文未到时弹幕元素 `opacity 0` 占位，译文到达显示，**500 ms 超时**强制显示原文；双行模式高度恒定（译文行先占位），轨道分配不受影响。
- **回放预取**：入队即翻译，基本 0 等待。
- 统计与诊断：已翻译/排队/缓存命中/本地模型命中率（移植 DanMage 的 `translate_stats` 思路）。

---

## 6. Edge 内置翻译模型 vs 本地替代

### 6.1 为什么独立客户端用不了

- Edge/Chrome 的 `Translator` / `LanguageDetector` 是**浏览器 Web API**（W3C Web Machine Learning WG 规范），只能在网页/扩展 JS 上下文调用；模型与运行时由浏览器下载、管理（Edge 的语言包组件 `EdgeTranslateKitLanguagePack`，Chrome 的内置翻译模型），**没有对本地进程开放的 IPC、CLI 或 Windows API**。
- 首次还需页面用户手势调用 `Translator.create()` 激活语言对；WebView2 运行时是否暴露该 API 取决于 Edge 版本与组件，不能作为产品依赖。
- 所以 DanMage 的「本地优先」链路（浏览器内 20–80 ms、零网络）在独立客户端必须换成自带推理。

### 6.2 可选方案对比

| 方案 | 模型/依赖 | 体积 | 延迟（CPU，短句 10–30 词） | 质量 | 适用 |
|---|---|---|---|---|---|
| 词表 | 381 条内置 | 0 | 0 ms | 高频弹幕很准 | 第一层 |
| Opus-MT / Marian int8（ONNX Runtime） | en→zh / ja→zh / ko→zh 各一个模型 | 每个 40–80 MB | 20–80 ms | 弹幕短句够用，直译为主 | **默认本地引擎** |
| NLLB-200-distilled-600M int8 | 单模型 200 语言 | ~600 MB | 100–300 ms | 中上，多语种省心 | 多源语言场景 |
| HY-MT1.5-1.8B（GGUF Q4_K_M，llama.cpp） | 腾讯混元开源翻译模型，33 语言、术语/上下文 | ~1.0–1.1 GB | 150–600 ms（GPU 更快） | 接近商业 API，口语/梗更好 | **可选高质量档** |
| Qwen2.5-1.5B / Qwen3-1.7B Instruct | GGUF | 1.0–1.2 GB | 200–700 ms | 好，需 prompt 约束 | 备选 |
| 本机 Ollama / LM Studio / Foundry Local | OpenAI 兼容 HTTP | 0（复用） | 取决于模型 | 取决于模型 | 高级用户；现有 BYO 引擎已能填 `http://127.0.0.1:11434/v1` |
| WebView2 隐藏页调 Translator API | 依赖 Edge | 0 | 20–80 ms | 同 Edge | **不推荐**：不稳定、依赖版本/手势/组件 |
| Windows AI APIs（Phi Silica 等） | 需 Copilot+ PC / Win11 新硬件 | 系统自带 | — | — | 硬件门槛高，不作默认 |

### 6.3 推荐落地

1. **引擎选择**（设置 → 翻译引擎）：`自动（本地→gtx）`、`Google 翻译`、`YouTube 翻译轨`（字幕用）、`自带 API Key`、`本机 Ollama / OpenAI 兼容`、`本地模型（实验）`。
2. **本地模型管理**（设置 → 本地模型）：下载到 `%LOCALAPPDATA%\StreamTube\models\`（可改到 D 盘），SHA-256 校验、进度条、删除；默认提供 Opus-MT 三个语言包（en/ja/ko→zh，合计约 150–200 MB）；高质量档 HY-MT1.5-1.8B Q4（约 1.1 GB）。
3. **运行时**：
   - ONNX Runtime（Rust `ort` crate，静态或动态库随包）跑 Marian/Opus-MT（int8）；
   - llama.cpp（Rust `llama-cpp-2` 或 sidecar `llama-server`）跑 GGUF；Vulkan 后端覆盖 N/A/AMD/Intel；
   - 模型加载按需、闲置 5 分钟释放内存；CPU 线程数 = 物理核 − 1，可设上限。
4. **许可提示**（实施时核对）：Opus-MT 模型 CC-BY-4.0；NLLB CC-BY-NC-4.0（不可商用）；HY-MT1.5 以官方仓库许可为准；llama.cpp MIT、ONNX Runtime MIT。

---

### 6.4 弹幕量大时的吞吐与模型选择

弹幕场景：短句（3–30 字）为主、口语/梗多、重复率高；热门直播峰值 10–30 条/秒，经「词表 + 缓存 + 跳过无字母/纯表情」后真正要译的约 1–10 条/秒，突发 15–20 条/秒。**要求：批量吞吐 ≥ 20 条/秒，单条延迟 ≤ 300–500 ms**（直播门控 500 ms 超时放原文）。

| 模型 | 参数量 / 体积 | 单条 CPU 延迟 | 批量吞吐（CPU 8 核） | 质量（短句/口语） | 语言覆盖 | 许可 | 定位 |
|---|---|---|---|---|---|---|---|
| 词表 381 条 | 0 | 0 ms | ∞ | 高频弹幕很准 | 内置 | 自研 | **Tier 0** |
| **Opus-MT / Marian int8（ORT）** | 74M / 40–80 MB/方向 | 15–40 ms | 200–500 条/秒（batch 16–32） | 直译够用，梗/俚语弱 | 每方向一个模型（en/ja/ko→zh） | CC-BY-4.0 | **Tier 1 默认快速本地** |
| M2M-100-418M int8 | 418M / ~400 MB | 60–150 ms | 80–150 条/秒 | 中下 | 100 语言单模型 | MIT | 多语种轻量备选 |
| NLLB-200-distilled-600M int8 | 600M / ~600 MB | 80–200 ms | 60–120 条/秒 | 中上 | 200 语言单模型 | CC-BY-NC-4.0（不可商用） | 多源语言备选 |
| **HY-MT1.5-1.8B GGUF Q4_K_M** | 1.8B / ~1.1 GB | CPU 0.5–1.2 s；GPU 0.1–0.3 s | 批量 8–12 条/请求：CPU 3–8 条/秒，GPU 30–80 条/秒 | **最好**（口语、术语、上下文） | 33 语言 | 以官方仓库为准 | **Tier 2 高质量档（有 GPU 时也可实时）** |
| Qwen3-0.6B / Qwen2.5-0.5B Q4 | 0.5–0.6B / ~400 MB | 80–250 ms | 批量 10 条：CPU 15–40 条/秒 | 中上（靠 prompt，需关思考模式） | 多语言 | Apache-2.0 | 轻量 LLM 折中 |
| gtx 批量（10 行/请求，2 lane） | 云 | 600–1000 ms/批 | ~16 条/秒 | 中上 | 全语言 | 免费端点 | **Tier 3 云兜底/突发溢出** |
| BYO LLM（DeepSeek / Qwen-turbo 等） | 云 | 0.4–1.5 s/批 | 取决于并发 | 最好 | 全语言 | 自备 | 高质量/长句兜底 |

**结论（按优先级）：**

1. **默认本地：Opus-MT / Marian int8 + ONNX Runtime**。短句 CPU 单条 15–40 ms，批量 16–32 条一次前向，吞吐几百条/秒，完全覆盖 30 条/秒的弹幕峰值；安装体积最小（en/ja/ko→zh 合计约 150–200 MB）。缺点：直译、上下文弱、每个源语言一个模型 → 用词表 + 缓存补梗，长句/低置信句再升级到 Tier 2/3。
2. **高质量档：HY-MT1.5-1.8B GGUF Q4（llama.cpp）**。质量明显好于 Opus-MT，支持术语与上下文；有独显（Vulkan/CUDA）时批量 8–12 条/请求可做到 100–300 ms/批，能实时；纯 CPU 时用作回放预取或「高质量模式」，不要做直播默认。
3. **突发溢出**：本地队列积压 > 1 s 或模型未装时，自动切 gtx 批量（10 行/请求、2 lane）或用户配置的 BYO LLM；网络恢复/队列清空后切回本地。
4. **调度**：优先级队列（屏上可见 > 未来 5 s > 预取）；批量窗口 120–250 ms 合并请求；同一文本去重合并（同一条弹幕刷屏只译一次）；编号协议 `1|…\n2|…` 失败逐条回退。
5. **不推荐**：NLLB-600M 作为中文主引擎（慢于 Opus-MT、许可是 NC）；M2M-100 质量偏弱；任何 4B 以上模型做直播实时（CPU 来不及，GPU 也抢播放器资源）。

### 6.5 本地模型不随客户端分发 + 自定义文件夹

**可以，且推荐这么做**：安装包只带运行时（ONNX Runtime / llama.cpp 动态库，约 10–30 MB）和 381 条词表；模型文件全部外置、用户自选目录。

- **目录配置**：设置 → 本地模型 → 「模型文件夹」，默认 `%LOCALAPPDATA%\StreamTube\models`，可改到任意路径（例如 `D:\Tools\StreamTube-models`）；写入 `settings.models_dir`；便携模式（存在 `streamtube.portable`）默认用 exe 同级 `models\`；支持环境变量 `STREAMTUBE_MODELS_DIR` 覆盖（优先级：设置 > 环境变量 > 便携 > 默认）。
- **目录约定**：`<models_dir>/<model_id>/manifest.json`（id、task=mt、src、tgt、quant、sha256、size、files）+ 模型文件（`model.onnx` + `tokenizer.json` 或 `*.gguf`）。启动时扫描注册，缺文件/校验失败标红并自动回落下一引擎。
- **下载与导入**：内置模型列表显示体积/速度/质量/许可，点下载选目录（断点续传 + SHA-256 + 进度 + 取消）；也支持「导入已有文件夹」（选目录后自动识别 gguf 或 onnx+tokenizer 并生成 manifest）；删除只删该 `<model_id>` 子目录并统计占用。
- **复用本机已有运行时**：检测 `http://127.0.0.1:11434`（Ollama）、`http://127.0.0.1:1234/v1`（LM Studio）、Foundry Local；有则直接作为 `OpenAI 兼容` 引擎，不必把模型复制进客户端目录。
- **降级链**：本地模型不可用/路径失效 → gtx 批量 → BYO → 原文（弹幕照常显示，不阻塞）。



## 7. 实时音频识别（ASR）配合直播的框架（下一步，不实施）

### 7.1 为什么需要

- 直播无 CC 字幕（或只有自动字幕但延迟/质量差）时，用播放音频直接识别原文 → 翻译 → 以字幕/弹幕形式显示。
- 回放无字幕视频同样适用；有字幕的视频继续走现有 CC 双语字幕，不抢资源。

### 7.2 管线

```
WASAPI Loopback（默认输出设备，可按 PID 过滤 Stream Tube 自身）
   ↓ 48k/16bit/2ch → 重采样 16k mono（rubato / webrtc-apm）
RingBuffer（约 2 s，无锁）
   ↓ 32 ms 帧
Silero VAD ONNX（语音/静音，静音 300–500 ms 断句，最长 8–12 s）
   ↓ 语音段（含 200 ms pre-roll）
ASR Worker（独立线程/进程，流式或段级）
   ↓ partial / final 文本 + 时间戳
Hypothesis Stabilizer（partial 连续 2 帧一致或超过 300 ms 才上屏；final 定稿）
   ↓ 句子队列（带最近 2–3 句上下文）
Translator（与弹幕/字幕共用队列，本地优先）
   ↓
Overlay（字幕层底部；或弹幕层顶部）
```

### 7.3 选型

| 环节 | 首选 | 备选 |
|---|---|---|
| 音频抓取 | `windows` crate WASAPI loopback（`AUDCLNT_STREAMFLAGS_LOOPBACK`，Win10 2004+ 可按进程 `AUDIOCLIENT_ACTIVATION_PARAMS` 过滤） | 虚拟声卡（VB-Cable）不推荐；libmpv `--ao=pcm` 写文件不实时 |
| VAD | Silero VAD ONNX（~2 MB，32 ms 帧） | WebRTC VAD（更轻，准确率低） |
| 流式 ASR（低延迟） | sherpa-onnx 流式 Zipformer 中英双语 / SenseVoice（Rust binding 或 sidecar，CPU 实时 RTF 0.1–0.3） | whisper-rs（whisper.cpp，Vulkan/CUDA，段级 1.5–3 s） |
| 段级 ASR（高质量） | faster-whisper（CTranslate2，large-v3-turbo / medium int8，GPU 可选） | YouDub 用的 Whisper large-v3-turbo + SentenceX 分句 |
| 翻译 | 本地 Opus-MT / HY-MT1.5 / gtx / BYO（与弹幕共用） | 直接语音→文本翻译（SeamlessM4T）暂不选，模型大、中文场景生态弱 |

### 7.4 延迟预算（流式本地，1080p 直播）

| 阶段 | 延迟 |
|---|---|
| WASAPI 缓冲 | 20–50 ms |
| 重采样 + 环形缓冲 | 10–30 ms |
| VAD 断句（静音判定） | 300–500 ms |
| 流式 ASR partial（首个结果） | 200–400 ms（sherpa-onnx CPU） |
| 稳定器 | 100–300 ms |
| 本地翻译（Opus-MT / HY-MT1.5） | 30–300 ms |
| **端到端** | **约 0.8–1.8 s**（段级 Whisper 方案 2–4 s） |

### 7.5 与弹幕/字幕的关系

- 统一 `OverlayBus`：字幕（CC 双语 / ASR）、弹幕（直播 / 回放）各自独立图层与开关，共享播放器时钟与设置缩放。
- 翻译队列共享限流与缓存（ASR 句子长，优先级高于弹幕；直播弹幕用批量低优先级）。
- ASR 占用 CPU/GPU 时自动降低弹幕密度/暂停本地模型翻译（切 gtx/BYO）。

---

## 8. 实施路线（里程碑）

| 阶段 | 内容 | 验收 |
|---|---|---|
| P1 回放弹幕（基础） | replay token + `get_live_chat_replay` + 时间轴调度 + 滚动/顶部/底部渲染 + 设置（开关/速度/透明度/字号/区域/密度/屏蔽词） | 任意有聊天回放的直播录像：弹幕与播放同步、seek 后恢复、不卡顿 |
| P2 弹幕翻译 | 词表 381 + 语言识别 + 批量 gtx + LRU/SQLite 缓存 + 门控 + 双行样式 + 统计 | 回放预取后译文即时显示；直播 500 ms 内出译文或放原文 |
| P3 本地翻译模型 | 模型管理页 + Opus-MT int8（ORT）+ HY-MT1.5-1.8B（llama.cpp 可选）+ 本机 Ollama 自动探测 | 断网可译；CPU 20–80 ms/句（Opus-MT）；不拖慢播放 |
| P4 直播弹幕 | 现有 live_chat 流接弹幕层 + 翻译门控 + 聊天面板/弹幕同开 + 发送弹幕 | 真实直播 10 条/秒 稳定 60 fps |
| P5 ASR 实时字幕（实验） | WASAPI loopback + Silero VAD + sherpa-onnx 流式 + 共用翻译 + 字幕层 | 无字幕直播 1–2 s 内出中文字幕，CPU 占用 < 30% |

---

## 9. 参考项目

| 项目 | 借鉴点 |
|---|---|
| [xenova/chat-downloader](https://github.com/xenova/chat-downloader) | YouTube 直播/回放聊天端点、continuation、`replayChatItemAction.videoOffsetTimeMsec`、`timeoutMs` 限幅、字段映射 |
| [teststaybaka/danmage](https://github.com/teststaybaka/danmage) + 本工作区 `danmage-src/` | 弹幕渲染/轨道/显示设置、381 条词表、语言识别、门控与双行恒定高度、统计 |
| [liuzhao1225/YouDub-Desktop](https://github.com/liuzhao1225/YouDub-Desktop) | 本地 ML 子进程按需拉起、Whisper large-v3-turbo、SentenceX 分句、LLM Provider 抽象、模型资源管理、DAG 流程（离线视频；无流式） |
| [Huanshere/VideoLingo](https://github.com/Huanshere/VideoLingo) | 字幕断句/翻译/上下文滑动窗口 |
| [k2-fsa/sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx) | 流式/离线 ASR（zipformer、SenseVoice），Rust/C API |
| [SYSTRAN/faster-whisper](https://github.com/SYSTRAN/faster-whisper) / [ggml-org/whisper.cpp](https://github.com/ggml-org/whisper.cpp) | CTranslate2 / GGML Whisper 推理 |
| [snakers4/silero-vad](https://github.com/snakers4/silero-vad) | 轻量 VAD（ONNX） |
| [Helsinki-NLP/Opus-MT](https://github.com/Helsinki-NLP/Opus-MT) / [facebook/nllb-200](https://github.com/facebookresearch/fairseq/tree/nllb) | 轻量 MT 模型 |
| [Tencent-HunYuan/HY-MT1.5](https://github.com/Tencent-HunYuan/HY-MT1.5) | 1.8B 开源翻译模型，GGUF/Ollama 部署 |
| [microsoft/onnxruntime](https://github.com/microsoft/onnxruntime) / [ggml-org/llama.cpp](https://github.com/ggml-org/llama.cpp) / [ollama/ollama](https://github.com/ollama/ollama) | 本地推理运行时 |
| TMSpeech、Wisp、Real-time-subtitle-translation、LiveCaptions-Translator | WASAPI loopback + sherpa-onnx / faster-whisper 的 Windows 实时字幕参考 |

---

## 10. 风险与注意

- Innertube 非公开接口：continuation 过期、结构变动、限流；需重连退避与「弹幕不可用但视频正常」的降级。
- gtx 与 YouTube 请求走客户端「设置 → 代理」（Clash `http://127.0.0.1:7897`）。
- 弹幕性能：同屏上限 + canvas 预排版是硬要求，避免重蹈字幕列表全量渲染的卡顿。
- 本地模型：内存/CPU 占用、GPU 驱动兼容（Vulkan/DirectML/CUDA）、安装包体积（模型按需下载，不打进安装包）；NLLB 的 CC-BY-NC 不可商用。
- 直播弹幕量大（>20 条/秒）时翻译按批量+限流+词表，必要时只译「非重复且含字母」的消息。
