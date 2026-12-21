//! Local offline translation: Opus-MT (Marian) int8 ONNX models from a
//! user-chosen folder, run with ONNX Runtime (`onnxruntime.dll`, loaded
//! dynamically at runtime). No model is bundled with the app.
//!
//! Folder layout (each model in its own sub folder of the models folder):
//!   opus-mt-en-zh/encoder.onnx, decoder.onnx, tokenizer.json, config.json,
//!   optional manifest.json {"src":"en","tgt":"zh"}
//! `onnxruntime.dll` is looked up next to the exe, in the models folder, or
//! via the `ORT_DYLIB_PATH` environment variable.

use crate::store::Settings;
use anyhow::{Result, anyhow};
use ort::session::Session;
use ort::value::Tensor;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// A model folder found in the models directory.
#[derive(Clone, Debug)]
pub struct LocalModel {
    pub id: String,
    pub dir: PathBuf,
    pub src: String,
    pub tgt: String,
}

/// One downloadable Opus-MT model (Xenova ONNX exports, quantized int8).
#[derive(Clone, Copy, Debug)]
pub struct ModelSpec {
    pub id: &'static str,
    pub src: &'static str,
    pub tgt: &'static str,
    pub repo: &'static str,
}

pub const OPUS_EN_ZH: ModelSpec = ModelSpec { id: "opus-mt-en-zh", src: "en", tgt: "zh", repo: "Xenova/opus-mt-en-zh" };

/// Precedence: settings > STREAMTUBE_MODELS_DIR > portable `models\` > default.
pub fn models_dir(s: &Settings) -> PathBuf {
    if !s.models_dir.trim().is_empty() {
        return PathBuf::from(s.models_dir.trim());
    }
    if let Ok(v) = std::env::var("STREAMTUBE_MODELS_DIR") {
        if !v.trim().is_empty() {
            return PathBuf::from(v.trim());
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("streamtube.portable").exists() {
                return dir.join("models");
            }
        }
    }
    dirs::data_local_dir().map(|d| d.join("StreamTube").join("models")).unwrap_or_else(|| PathBuf::from("models"))
}

/// Where onnxruntime.dll lives.
pub fn dll_path(s: &Settings) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("ORT_DYLIB_PATH") {
        let p = PathBuf::from(p);
        if p.exists() {
            return Some(p);
        }
    }
    let mut cands = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            cands.push(d.join("onnxruntime.dll"));
            cands.push(d.join("onnxruntime").join("onnxruntime.dll"));
        }
    }
    let md = models_dir(s);
    cands.push(md.join("onnxruntime.dll"));
    cands.push(md.join("runtime").join("onnxruntime.dll"));
    cands.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("third_party").join("onnxruntime").join("onnxruntime.dll"));
    cands.into_iter().find(|p| p.exists())
}

fn env() -> Result<&'static ort::environment::Environment> {
    static ENV: OnceLock<Result<ort::environment::Environment, String>> = OnceLock::new();
    let r = ENV.get_or_init(|| {
        let s = crate::store::settings_snapshot();
        let dll = dll_path(&s).ok_or_else(|| {
            "onnxruntime.dll not found (place it next to streamtube.exe or in the models folder, or set ORT_DYLIB_PATH)".to_string()
        })?;
        let e = ort::init_from(&dll).map_err(|e| format!("onnxruntime load failed: {e}"))?.build().map_err(|e| format!("onnxruntime init failed: {e}"))?;
        Ok(e)
    });
    match r {
        Ok(e) => Ok(e),
        Err(e) => Err(anyhow!("{e}")),
    }
}

/// Normalise a language code ("zh-CN" / "zh-Hans" / "zh" -> "zh").
pub fn norm_lang(code: &str) -> String {
    match code.to_lowercase().as_str() {
        "zh" | "zh-cn" | "zh-tw" | "zh-hans" | "zh-hant" | "cmn" | "chinese" => "zh".into(),
        "ja" | "ja-jp" | "japanese" => "ja".into(),
        "ko" | "ko-kr" | "korean" => "ko".into(),
        "en" | "en-us" | "en-gb" | "english" => "en".into(),
        other => other.split('-').next().unwrap_or(other).to_string(),
    }
}

/// Cheap source language guess for short chat / subtitle lines.
pub fn detect_source(text: &str) -> &'static str {
    if text.chars().any(|c| ('\u{3040}'..='\u{30ff}').contains(&c)) {
        return "ja";
    }
    if text.chars().any(|c| ('\u{ac00}'..='\u{d7af}').contains(&c)) {
        return "ko";
    }
    if text.chars().any(|c| ('\u{0400}'..='\u{04ff}').contains(&c)) {
        return "ru";
    }
    if text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) {
        return "zh";
    }
    "en"
}

/// Models present in the models folder (folders with encoder/decoder/tokenizer).
pub fn scan_models(s: &Settings) -> Vec<LocalModel> {
    let dir = models_dir(s);
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        if !(p.join("encoder.onnx").exists() && p.join("decoder.onnx").exists() && p.join("tokenizer.json").exists()) {
            continue;
        }
        let mut src = String::new();
        let mut tgt = String::new();
        if let Ok(txt) = std::fs::read_to_string(p.join("manifest.json")) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                src = v.get("src").and_then(|x| x.as_str()).unwrap_or("").to_string();
                tgt = v.get("tgt").and_then(|x| x.as_str()).unwrap_or("").to_string();
            }
        }
        if src.is_empty() || tgt.is_empty() {
            let name = e.file_name().to_string_lossy().to_lowercase();
            let parts: Vec<&str> = name.split('-').collect();
            if parts.len() >= 2 {
                src = parts[parts.len() - 2].to_string();
                tgt = parts[parts.len() - 1].to_string();
            }
        }
        if src.is_empty() || tgt.is_empty() {
            continue;
        }
        out.push(LocalModel { id: e.file_name().to_string_lossy().to_string(), dir: p, src: norm_lang(&src), tgt: norm_lang(&tgt) });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

struct Sp {
    vocab: HashMap<String, (i64, f32)>,
    pieces: Vec<String>,
    min_score: f32,
}

impl Sp {
    fn load(path: &Path) -> Result<Self> {
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path)?)?;
        let vocab_arr = v.pointer("/model/vocab").and_then(|x| x.as_array()).ok_or_else(|| anyhow!("tokenizer.json has no model.vocab"))?;
        let mut vocab = HashMap::new();
        let mut pieces = Vec::new();
        let mut min_score = 0.0f32;
        for (i, item) in vocab_arr.iter().enumerate() {
            let p = item.get(0).and_then(|x| x.as_str()).unwrap_or("").to_string();
            let s = item.get(1).and_then(|x| x.as_f64()).unwrap_or(0.0) as f32;
            if s < min_score {
                min_score = s;
            }
            vocab.insert(p.clone(), (i as i64, s));
            pieces.push(p);
        }
        Ok(Sp { vocab, pieces, min_score })
    }

    /// SentencePiece unigram Viterbi over `▁`-prefixed text.
    fn encode(&self, text: &str) -> Vec<i64> {
        let words: Vec<&str> = text.split_whitespace().collect();
        let norm = format!("▁{}", words.join("▁"));
        let chars: Vec<char> = norm.chars().collect();
        let n = chars.len();
        let mut best = vec![f32::NEG_INFINITY; n + 1];
        let mut prev = vec![0usize; n + 1];
        let mut prev_tok: Vec<Option<i64>> = vec![None; n + 1];
        best[0] = 0.0;
        for i in 0..n {
            if !best[i].is_finite() {
                continue;
            }
            let mut piece = String::new();
            for j in i..n.min(i + 16) {
                piece.push(chars[j]);
                if let Some(&(id, score)) = self.vocab.get(&piece) {
                    let cand = best[i] + score;
                    if cand > best[j + 1] {
                        best[j + 1] = cand;
                        prev[j + 1] = i;
                        prev_tok[j + 1] = Some(id);
                    }
                }
            }
            let cand = best[i] + self.min_score - 10.0;
            if cand > best[i + 1] {
                best[i + 1] = cand;
                prev[i + 1] = i;
                prev_tok[i + 1] = None;
            }
        }
        let mut ids = Vec::new();
        let mut pos = n;
        while pos > 0 {
            ids.push(prev_tok[pos].unwrap_or(2));
            pos = prev[pos];
        }
        ids.reverse();
        ids
    }

    fn decode(&self, ids: &[i64], special: &[i64]) -> String {
        let mut s = String::new();
        for &id in ids {
            if special.contains(&id) {
                continue;
            }
            if let Some(p) = self.pieces.get(id as usize) {
                s.push_str(p);
            }
        }
        s.replace('▁', " ").trim().to_string()
    }
}

struct Loaded {
    enc: Session,
    dec: Session,
    sp: Sp,
    start_ids: Vec<i64>,
    eos: i64,
    pad: i64,
}

impl Loaded {
    fn translate(&mut self, text: &str) -> Result<String> {
        // keep inputs short; danmaku and subtitle sentences are far below this
        let text: String = text.chars().take(400).collect();
        let mut ids = self.sp.encode(&text);
        if ids.is_empty() {
            return Ok(String::new());
        }
        ids.push(self.eos);
        let n = ids.len() as i64;
        let input_ids = Tensor::from_array((vec![1i64, n], ids.clone()))?;
        let mask = Tensor::from_array((vec![1i64, n], vec![1i64; ids.len()]))?;
        let enc_out = self.enc.run(ort::inputs!["input_ids" => input_ids, "attention_mask" => mask])?;
        let (hshape, hdata) = enc_out["last_hidden_state"].try_extract_tensor::<f32>()?;
        let shape: Vec<i64> = hshape.iter().map(|&x| x as i64).collect();
        let hidden: Vec<f32> = hdata.to_vec();
        drop(enc_out);
        let mut dec_ids: Vec<i64> = self.start_ids.clone();
        let start_len = dec_ids.len();
        let mut generated: Vec<i64> = Vec::new();
        for _ in 0..96 {
            let dlen = dec_ids.len() as i64;
            let d_input = Tensor::from_array((vec![1i64, dlen], dec_ids.clone()))?;
            let e_mask = Tensor::from_array((vec![1i64, n], vec![1i64; ids.len()]))?;
            let e_hid = Tensor::from_array((shape.clone(), hidden.clone()))?;
            let out = self.dec.run(ort::inputs![
                "input_ids" => d_input,
                "encoder_attention_mask" => e_mask,
                "encoder_hidden_states" => e_hid
            ])?;
            let (lshape, logits) = out["logits"].try_extract_tensor::<f32>()?;
            let vocab = *lshape.last().unwrap() as usize;
            let total = logits.len();
            let row = &logits[total - vocab..];
            let mut best = 0usize;
            let mut best_v = f32::NEG_INFINITY;
            for (i, &v) in row.iter().enumerate() {
                if i as i64 == self.pad {
                    continue;
                }
                if v > best_v {
                    best_v = v;
                    best = i;
                }
            }
            let next = best as i64;
            if next == self.eos {
                break;
            }
            generated.push(next);
            dec_ids.push(next);
        }
        let _ = start_len;
        let out = self.sp.decode(&generated, &[self.eos, self.pad, 1]);
        if out.is_empty() {
            Ok(text)
        } else {
            Ok(out)
        }
    }
}

type ModelCache = Mutex<HashMap<PathBuf, Arc<Mutex<Loaded>>>>;

fn cache() -> &'static ModelCache {
    static C: OnceLock<ModelCache> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_model(dir: &Path) -> Result<Arc<Mutex<Loaded>>, String> {
    if let Some(m) = cache().lock().ok().and_then(|c| c.get(dir).cloned()) {
        return Ok(m);
    }
    let env = env().map_err(|e| e.to_string())?;
    let sp = Sp::load(&dir.join("tokenizer.json")).map_err(|e| format!("tokenizer: {e}"))?;
    // read optional config for special token ids
    let mut start = 65000i64;
    let mut eos = 0i64;
    let mut pad = 65000i64;
    if let Ok(txt) = std::fs::read_to_string(dir.join("config.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
            start = v.get("decoder_start_token_id").and_then(|x| x.as_i64()).unwrap_or(start);
            eos = v.get("eos_token_id").and_then(|x| x.as_i64()).unwrap_or(eos);
            pad = v.get("pad_token_id").and_then(|x| x.as_i64()).unwrap_or(pad);
        }
    }
    let mut start_ids = vec![start];
    // multi-target Marian models need the target language token at decoder start
    for tok in [">>cmn_Hans<<", ">>zho_Hans<<", ">>zho<<"] {
        if let Some(&(id, _)) = sp.vocab.get(tok) {
            start_ids.push(id);
            break;
        }
    }
    let threads = std::thread::available_parallelism().map(|n| (n.get() / 2).clamp(1, 4) as usize).unwrap_or(2);
    let enc = Session::builder(env)
        .map_err(|e| format!("encoder builder: {e}"))?
        .with_intra_threads(threads)
        .map_err(|e| format!("encoder threads: {e}"))?
        .commit_from_file(dir.join("encoder.onnx"))
        .map_err(|e| format!("encoder.onnx: {e}"))?;
    let dec = Session::builder(env)
        .map_err(|e| format!("decoder builder: {e}"))?
        .with_intra_threads(threads)
        .map_err(|e| format!("decoder threads: {e}"))?
        .commit_from_file(dir.join("decoder.onnx"))
        .map_err(|e| format!("decoder.onnx: {e}"))?;
    let loaded = Arc::new(Mutex::new(Loaded { enc, dec, sp, start_ids, eos, pad }));
    if let Ok(mut c) = cache().lock() {
        c.insert(dir.to_path_buf(), loaded.clone());
    }
    Ok(loaded)
}

/// Translate one short text with the best local model for its detected source
/// language. Returns `Ok(original)` when the text is already in the target
/// language (echo).
pub fn translate(text: &str, target: &str, s: &Settings) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    let tgt = norm_lang(target);
    let src = detect_source(text);
    if src == tgt {
        return Ok(text.to_string());
    }
    let models = scan_models(s);
    let model = models
        .iter()
        .find(|m| m.src == src && m.tgt == tgt)
        .or_else(|| models.iter().find(|m| m.src == "en" && m.tgt == tgt && src != "ja" && src != "ko"))
        .ok_or_else(|| format!("No local model for {src} → {tgt} in {}", models_dir(s).display()))?;
    let loaded = load_model(&model.dir)?;
    let mut m = loaded.lock().map_err(|_| "model lock poisoned".to_string())?;
    m.translate(text).map_err(|e| format!("local translation failed: {e}"))
}

/// Download an Opus-MT ONNX model into the models folder (skips files already
/// present). `progress` is called with (downloaded, total) per file.
pub fn download_model(spec: &ModelSpec, s: &Settings, mut progress: impl FnMut(u64, Option<u64>) -> bool) -> Result<PathBuf, String> {
    let dir = models_dir(s).join(spec.id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let files = [
        ("encoder.onnx", "onnx/encoder_model_quantized.onnx"),
        ("decoder.onnx", "onnx/decoder_model_quantized.onnx"),
        ("tokenizer.json", "tokenizer.json"),
        ("config.json", "config.json"),
    ];
    for (local, remote) in files {
        let path = dir.join(local);
        if std::fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false) {
            continue;
        }
        let url = format!("https://huggingface.co/{}/resolve/main/{}", spec.repo, remote);
        let tmp = path.with_extension("part");
        let mut f = std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        crate::api::http::download_to(&url, &mut f, |d, t| progress(d, t)).map_err(|e| format!("{url}: {e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let manifest = serde_json::json!({"id": spec.id, "src": spec.src, "tgt": spec.tgt, "engine": "opus-mt-onnx"});
    std::fs::write(dir.join("manifest.json"), serde_json::to_vec_pretty(&manifest).unwrap_or_default()).map_err(|e| e.to_string())?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_normalisation_and_detection() {
        assert_eq!(norm_lang("zh-CN"), "zh");
        assert_eq!(norm_lang("en-US"), "en");
        assert_eq!(detect_source("hello there"), "en");
        assert_eq!(detect_source("こんにちは"), "ja");
        assert_eq!(detect_source("안녕하세요"), "ko");
        assert_eq!(detect_source("你好世界"), "zh");
    }

    #[test]
    fn unigram_encoder_decoder_roundtrip_with_small_vocab() {
        let mut vocab = HashMap::new();
        let pieces = vec!["</s>".to_string(), "<unk>".to_string(), "▁hello".to_string(), "▁world".to_string(), "▁".to_string()];
        for (i, p) in pieces.iter().enumerate() {
            vocab.insert(p.clone(), (i as i64, -1.0f32));
        }
        let sp = Sp { vocab, pieces, min_score: -1.0 };
        let ids = sp.encode("hello world");
        assert_eq!(ids, vec![2, 3]);
        assert_eq!(sp.decode(&[2, 3], &[0, 1]), "hello world");
    }
}
