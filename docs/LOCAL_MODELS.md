# 本地翻译模型使用教程

Stream Tube 的「本地模型」是完全离线的机器翻译：模型文件放在你自己选的文件夹里，客户端只用
`onnxruntime.dll` 做推理，不联网、不占配额。本教程说明模型是什么、放哪里、怎么下、怎么选、出问题怎么查。

---

## 1. 它是什么

- 引擎：**Opus-MT（Marian）** 英→中等翻译模型，导出为 ONNX、int8 量化，配 ONNX Runtime 运行。
- 客户端自带：`onnxruntime.dll`（约 12 MB，随安装包/便携 zip 一起分发）。
- 客户端**不带模型**：模型约 110 MB/语言对，按需下载或手动放入自定义文件夹。
- 翻译流程：识别源语言（假名→日、谚文→韩、西里尔→俄、CJK→中、其余按英文）→ 找对应 `src→tgt` 模型 → 分词（SentencePiece Unigram）→ 编码 → 逐词贪心解码 → 输出。
- 适合：弹幕、短字幕（几词到二十来词）。长句、俚语、需要上下文润色的内容仍建议用 Google 翻译或自带 API Key。

---

## 2. 快速开始（3 步）

1. 设置 → **后端与网络** → **Local models folder** → 点 **Choose folder…**，选一个空文件夹
   （例如 `D:\Tools\StreamTube-models`；不选则用默认 `%LOCALAPPDATA%\StreamTube\models`）。
2. 同一页 **Local models** 行点 **Download English → Chinese model (110 MB)**，等待完成
   （走应用里设置的代理；完成后该行会显示 `opus-mt-en-zh`）。
3. 设置 → **Bilingual subtitles** → **Translation engine** 选 **Local models (offline)**（字幕用）；
   设置 → **Danmaku** → **Translation engine** 选 **Local models (offline)**（弹幕用，可单独设置）。
   断网即可翻译。

> 推荐组合：字幕用 Google 翻译（质量好），弹幕用本地模型（量大、免费、低延迟）。

---

## 3. 文件夹结构与语言对

```
<模型文件夹>\
├─ onnxruntime.dll          （可放这里，也可放在 streamtube.exe 同级）
└─ opus-mt-en-zh\           （文件夹名任意，推荐 opus-mt-<src>-<tgt>）
   ├─ encoder.onnx          编码器（int8 量化约 50 MB）
   ├─ decoder.onnx          解码器（int8 量化约 57 MB）
   ├─ tokenizer.json        SentencePiece Unigram 词表（约 6 MB）
   ├─ config.json           可选，读取 decoder_start_token_id / eos / pad
   └─ manifest.json         可选：{"src":"en","tgt":"zh"}；没有时按文件夹名识别
```

- 语言代码：`en`、`ja`、`ko`、`ru`、`zh`（`zh-CN`/`zh-TW`/`zh-Hans` 都归一为 `zh`）。
- 客户端会扫描模型文件夹的每个子目录：同时有 `encoder.onnx`、`decoder.onnx`、`tokenizer.json` 才注册。
- 选择逻辑：优先精确匹配 `源语言 → 目标语言`；没有时，非日/韩源语言可回退到 `en → 目标语言`；
  源语言与目标语言相同直接显示原文（不调用模型）。
- 目前应用内一键下载的只有 **英→中**（`Xenova/opus-mt-en-zh` 的 int8 量化 ONNX）。其它语言对
  可以手动放入兼容的 Opus-MT ONNX 目录（见下节）。

---

## 4. 手动添加其它语言模型

以 `Helsinki-NLP/opus-mt-ja-zh`（日→中）为例，用 Python 导出 ONNX：

```bash
pip install optimum[onnxruntime] transformers sentencepiece
optimum-cli export onnx --model Helsinki-NLP/opus-mt-ja-zh --task text2text-generation-with-past ja-zh-onnx/
# 需要文件：encoder_model.onnx、decoder_model.onnx（或 merged）、tokenizer.json、config.json
# 重命名并放到模型文件夹：D:\Tools\StreamTube-models\opus-mt-ja-zh\
#   encoder.onnx / decoder.onnx / tokenizer.json / config.json
#   manifest.json：{"src":"ja","tgt":"zh"}
```

- 也可以用 Hugging Face 上任何导出了 `encoder_model*.onnx` / `decoder_model*.onnx` + `tokenizer.json` 的
  Opus-MT 仓库（下载时选 **quantized** 版本，体积约 100 MB；fp32 版约 425 MB）。
- 下载慢或连不上 Hugging Face：先开代理，或在浏览器/下载器里下载后手动放进文件夹。
- `tokenizer.json` 必须是 Hugging Face `tokenizers` 格式的 Unigram（Opus-MT 导出默认就是）。

---

## 5. 模型怎么选（参考）

| 需求 | 建议 |
|---|---|
| 只译英文字幕/弹幕到中文 | 下载 `opus-mt-en-zh` 即可（约 110 MB） |
| 日文/韩文直播弹幕多 | 手动加 `opus-mt-ja-zh` / `opus-mt-ko-zh`（各自约 110 MB） |
| 要更高质量、可接受联网 | 引擎选 Google 翻译（字幕推荐） |
| 要更高质量且离线 | 自带 API Key 填本机 Ollama（如 `http://127.0.0.1:11434/v1` + HY-MT1.5-1.8B 等模型） |
| 磁盘紧张 | 只留用到的语言对；删除对应子文件夹即可，设置页会实时反映 |

---

## 6. 速度与资源

- 实测（CPU 4 线程、ONNX Runtime 1.22.0、int8）：8 个输出词的英文句子约 **0.24 秒**；短弹幕一般 0.1–0.3 秒。
- 模型首次使用时加载（约 0.1–0.5 秒），之后常驻内存缓存；空闲不额外占用。
- 弹幕走本地模型时按「一条一译、译完立刻应用」处理，直播门控等待从 0.5 秒放宽到 1.2 秒；
  已经在屏幕上滚动的弹幕不会中途从英文变中文（发出时没译好就保持原文，后续弹幕用缓存）。
- 回放弹幕提前 60 秒预取翻译，正常不会等。

---

## 7. 常见问题

| 现象 | 原因与处理 |
|---|---|
| 状态面板显示 `No local model for en → zh in ...` | 模型文件夹里没有对应模型：检查子目录是否含三个必需文件，或点下载按钮 |
| `onnxruntime.dll not found` | 把 `onnxruntime.dll` 放到 `streamtube.exe` 同级或模型文件夹，或设环境变量 `ORT_DYLIB_PATH` 指向它 |
| 下载按钮失败 | 应用内下载走「设置 → 后端与网络 → 代理」；确认代理可用（Clash `http://127.0.0.1:7897`），或手动下载放入 |
| 翻译没跟上、纯英文滚一会才变中文 | 本地模型比云端慢：确认弹幕引擎是 Local 且模型已加载；把 Danmaku 的 Max per second 调低；或弹幕改回 Google 翻译、字幕用本地 |
| 状态面板「缓存」看着多但没生效 | 缓存按**当前视频**统计（换视频会清零）；「接下来 30 秒（已译/总数）」才是即将上屏的弹幕是否已译好 |
| 想换模型目录 | 设置页点 **Choose folder…** 重新选；选 **Reset** 回到默认目录 |

---

## 8. 目录优先级

1. 设置 → 后端与网络 → Local models folder
2. 环境变量 `STREAMTUBE_MODELS_DIR`
3. 便携模式（存在 `streamtube.portable`）：`streamtube.exe` 同级 `models\`
4. 默认：`%LOCALAPPDATA%\StreamTube\models`
