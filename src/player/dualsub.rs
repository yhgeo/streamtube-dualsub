//! Bilingual subtitles, ported from the "Dual Subtitles for YouTube" browser
//! extension (sentence edition 3.7.5, see `dualsub/` in the workspace).
//!
//! The extension hooks YouTube's own timedtext requests and paints a DOM overlay.
//! Stream Tube already has the caption tracks (Innertube `CaptionTrack.json3_url`)
//! and draws its picture with libmpv, so this module owns the data side only:
//!
//! * `parse_json3` — cues with word clocks (`lastOff`) from YouTube's json3,
//!   including the `>>` speaker-marker strip the extension applies at birth.
//! * `compute_sentence_groups` — rebuild whole sentences from rolling ASR
//!   fragments (word-clock pauses, sentence punctuation, width-derived character
//!   caps, CJK share), or one cue per unit on manual tracks.
//! * `span_original_text` / `tlang_span_text` — stitch a sentence's fragments,
//!   dropping the overlapping tail YouTube's scrolling captions repeat.
//! * translation engines — YouTube's own translated track (`tlang`), the keyless
//!   Google endpoint (`gtx`), or an OpenAI-compatible LLM with the user's key.
//! * `DualState` — the runtime: active sentence on the playback clock,
//!   per-sentence translation cache, prefetch jobs, panel rows.
//!
//! Rendering lives in `player/view.rs` (overlay) and `ui/pages/watch.rs`
//! (subtitle list panel); the controller (`player/controller.rs`) drives the
//! clock and the background translation worker.

use super::local_mt;
use crate::api::http;
use crate::store::Settings;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

pub const CHAR_CAP_MIN: usize = 78;
pub const CHAR_CAP_MAX: usize = 165;
pub const PAUSE_BREAK_MS: u64 = 500;
pub const SENTENCE_HOLD_MS: u64 = 900;
pub const ZERO_DUR_FLOOR_MS: u64 = 1000;
/// How long a still-pending sentence keeps the previous translation on screen
/// before the translation line goes blank (no "…" placeholder bubble).
pub const PENDING_CLEAR_MS: u64 = 2500;
/// Pacing between keyless gtx requests. The old 1200ms (the extension's
/// conservative default) let a 4-sentence window fall behind real speech.
pub const GTX_MIN_INTERVAL_MS: u64 = 400;
pub const BYO_MIN_INTERVAL_MS: u64 = 250;
/// A blocked/hung translation endpoint must fail fast: the global 30s HTTP
/// timeout used to stall the worker for half a minute on every sentence.
pub const GTX_TIMEOUT_SECS: u64 = 6;
pub const LLM_TIMEOUT_SECS: u64 = 30;
/// Consecutive network failures before auto mode retries YouTube's own track.
pub const GTX_FALLBACK_FAILS: u32 = 2;
pub const PANEL_MAX_ROWS: usize = 6000;
const NEAREST_TCUE_TOLERANCE_MS: u64 = 1200;

/// Target languages offered for the translation line (the extension's list,
/// trimmed to the ones the client's own UI already names).
pub const DUAL_TARGETS: &[(&str, &str)] = &[
    ("zh-CN", "Chinese (Simplified)"),
    ("zh-TW", "Chinese (Traditional)"),
    ("en", "English"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("es", "Spanish"),
    ("fr", "French"),
    ("de", "German"),
    ("ru", "Russian"),
    ("pt", "Portuguese"),
    ("it", "Italian"),
    ("vi", "Vietnamese"),
    ("ar", "Arabic"),
    ("tr", "Turkish"),
    ("id", "Indonesian"),
];

pub const DUAL_ENGINES: &[(&str, &str)] = &[
    ("auto", "Auto (YouTube, then Google Translate)"),
    ("tlang", "YouTube translated track"),
    ("gtx", "Google Translate"),
    ("byo", "Own API key (OpenAI-compatible)"),
    ("local", "Local models (offline)"),
];

/// One caption cue (or one translated cue from `tlang`).
#[derive(Clone, Debug, Default)]
pub struct Cue {
    pub start: u64,
    pub dur: u64,
    /// effective end, filled by `compute_cue_ends`
    pub end: u64,
    pub text: String,
    /// aligned translation carried on the cue (tlang, paired by event order)
    pub trans: String,
    /// absolute time of the last word (word clock); equals `start` without one
    pub last_off: u64,
}

/// A display unit: a whole sentence (or one cue in non-sentence mode).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub start_idx: usize,
    pub end_idx: usize,
    /// raw join of the cue texts, used as the translation input
    pub text: String,
    pub start: u64,
    pub end: u64,
}

/// What the translation line should show for a unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trans {
    /// a translated line
    Text(String),
    /// source already speaks the target (or the engine echoed it back)
    SameLang,
    /// translation is still on its way
    Pending,
    /// the extension's "leave the line alone": a stranded punctuation-only
    /// fragment that would wipe the sentence already on screen
    Hold,
    /// no translation exists for this unit
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Gtx,
    Llm,
    Local,
}

/// A translation request for the background worker.
#[derive(Clone, Debug)]
pub struct Job {
    pub epoch: u64,
    pub unit: usize,
    pub text: String,
    pub target: String,
    pub kind: JobKind,
    pub base_url: String,
    pub model: String,
    pub key: String,
}

#[derive(Clone, Debug)]
pub struct TranslateError {
    /// the endpoint could not be reached at all (offline, blocked, DNS)
    pub netfail: bool,
    pub rate_limited: bool,
    pub message: String,
}

impl TranslateError {
    fn netfail(message: impl Into<String>) -> Self {
        Self { netfail: true, rate_limited: false, message: message.into() }
    }
    fn limited(message: impl Into<String>) -> Self {
        Self { netfail: false, rate_limited: true, message: message.into() }
    }
    fn other(message: impl Into<String>) -> Self {
        Self { netfail: false, rate_limited: false, message: message.into() }
    }
}

// ───────────────────────── json3 parsing ─────────────────────────

/// Parse a json3 timedtext payload into cues, preserving event order (the
/// original and the tlang responses are paired by event order before sorting).
/// Same normalisation as the extension's `parseJson3`: collapse whitespace,
/// strip the `>>` / `>>>` speaker-change markers ASR tracks carry.
pub fn parse_json3(payload: &Value) -> Vec<Cue> {
    let Some(events) = payload.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut cues = Vec::new();
    for event in events {
        let Some(segs) = event.get("segs").and_then(Value::as_array) else {
            continue;
        };
        let mut text = String::new();
        let mut off = 0u64;
        for seg in segs {
            let Some(utf8) = seg.get("utf8").and_then(Value::as_str) else {
                continue;
            };
            text.push_str(utf8);
            // Track the last NON-BLANK word's offset: blank segs ("\n") may
            // carry a tOffsetMs too and would inflate the word clock.
            if !utf8.trim().is_empty() {
                if let Some(t) = seg.get("tOffsetMs").and_then(Value::as_u64) {
                    off = t;
                }
            }
        }
        let text = strip_speaker_marks(&text.split_whitespace().collect::<Vec<_>>().join(" "));
        if text.is_empty() {
            continue;
        }
        let start = event.get("tStartMs").and_then(Value::as_u64).unwrap_or(0);
        let dur = event.get("dDurationMs").and_then(Value::as_u64).unwrap_or(0);
        cues.push(Cue {
            start,
            dur,
            end: start + dur,
            text,
            trans: String::new(),
            last_off: start + off,
        });
    }
    cues
}

/// `text.replace(/(^|\s)>{2,}\s*/g, "$1").trim()` from the extension.
fn strip_speaker_marks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '>' {
            let mut run = 1usize;
            while chars.peek() == Some(&'>') {
                chars.next();
                run += 1;
            }
            let at_boundary = out.is_empty() || out.ends_with(' ');
            if run >= 2 && at_boundary {
                while chars.peek().is_some_and(|c| c.is_whitespace()) {
                    chars.next();
                }
                continue;
            }
            for _ in 0..run {
                out.push('>');
            }
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

/// Effective end for each start-sorted cue. Zero-duration cues extend to the
/// next cue's start (or a floor for the last one) so they are not a hole.
pub fn compute_cue_ends(list: &mut [Cue]) {
    for i in 0..list.len() {
        let (start, dur) = (list[i].start, list[i].dur);
        let mut end = start + dur;
        if dur == 0 {
            end = if i + 1 < list.len() { list[i + 1].start } else { start + ZERO_DUR_FLOOR_MS };
            if end <= start {
                end = start + ZERO_DUR_FLOOR_MS;
            }
        }
        list[i].end = end;
    }
}

// ───────────────────────── language helpers ─────────────────────────

/// YouTube's timedtext wants `zh-Hans` / `zh-Hant` for translation targets.
pub fn map_tlang(code: &str) -> String {
    match code {
        "zh-CN" => "zh-Hans".into(),
        "zh-TW" => "zh-Hant".into(),
        other => other.into(),
    }
}

fn norm_lang(code: &str) -> String {
    let c = code.trim().to_ascii_lowercase();
    match c.as_str() {
        "zh-cn" | "zh-sg" | "zh-my" | "zh-hans" => "zh-hans".into(),
        "zh-tw" | "zh-hk" | "zh-mo" | "zh-hant" => "zh-hant".into(),
        "in" => "id".into(),
        "iw" => "he".into(),
        _ => c,
    }
}

/// True when translating a track in `track` into `target` is a known no-op.
/// Chinese needs script-level care: Hans<->Hant and a bare "zh" stay real
/// translations (see `isSameLang` in the extension's inject.js).
pub fn is_same_lang(track: &str, target: &str) -> bool {
    let a = norm_lang(track);
    let b = norm_lang(target);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let (ab, bb) = (a.split('-').next().unwrap_or(""), b.split('-').next().unwrap_or(""));
    if ab != bb {
        return false;
    }
    ab != "zh"
}

pub fn target_language_name(code: &str) -> &str {
    DUAL_TARGETS.iter().find(|(c, _)| *c == code).map(|(_, n)| *n).unwrap_or(code)
}

// ───────────────────────── sentence grouping ─────────────────────────

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF)
}

/// Characters that fit on one line of the overlay, from the player's width and
/// the original line's font size (Latin advance ~0.52em, 90% of the player).
pub fn sentence_char_cap(player_width: f32, font_size: f32) -> usize {
    let w = if player_width > 0.0 { player_width } else { 1000.0 };
    let fs = font_size.max(12.0);
    let per = ((w * 0.9) / (fs * 0.52)).floor();
    per.clamp(CHAR_CAP_MIN as f32, CHAR_CAP_MAX as f32) as usize
}

/// `SENT_END_RE` from the extension: sentence-final punctuation with an
/// optional closing quote/bracket after it.
fn ends_sentence(text: &str) -> bool {
    let trimmed = text.trim_end();
    let mut chars = trimmed.chars().rev().peekable();
    while let Some(&c) = chars.peek() {
        if matches!(c, '"' | '\'' | '\u{201d}' | '\u{2019}' | '」' | '』' | '》' | '】' | ')' | '）' | ']') {
            chars.next();
        } else {
            break;
        }
    }
    matches!(chars.next(), Some('.' | '!' | '?' | '…' | '。' | '！' | '？'))
}

fn push_group(list: &[Cue], s: usize, end_idx: usize, groups: &mut Vec<Group>, to_group: &mut [usize]) {
    let g = groups.len();
    let mut parts = Vec::with_capacity(end_idx - s + 1);
    for k in s..=end_idx {
        to_group[k] = g;
        parts.push(list[k].text.as_str());
    }
    groups.push(Group {
        start_idx: s,
        end_idx,
        text: parts.join(" "),
        start: list[s].start,
        end: list[end_idx].end,
    });
}

/// Rebuild sentences from start-sorted, ends-computed cues. Port of the
/// extension's `computeSentenceGroups`:
/// 1. sentence-final punctuation (manual tracks; ASR has none)
/// 2. real speech pause > `PAUSE_BREAK_MS` measured from the LAST WORD of a
///    cue to the next cue's start (only when the cue has a word clock)
/// 3. word/character caps, cutting back at the largest pause in the group
/// Manual tracks never merge: one cue is one sentence.
pub fn compute_sentence_groups(list: &[Cue], manual_track: bool, player_width: f32, orig_size: f32) -> (Vec<Group>, Vec<usize>) {
    let mut groups: Vec<Group> = Vec::new();
    let mut to_group = vec![0usize; list.len()];
    if list.is_empty() {
        return (groups, to_group);
    }
    let wc = |t: &str| t.split_whitespace().count();

    let probe = list.iter().take(40).map(|c| c.text.as_str()).collect::<Vec<_>>().join(" ");
    let probe_len = probe.chars().count();
    let cjk_count = probe.chars().filter(|c| is_cjk(*c)).count();
    let cjk_share = if probe_len > 0 { cjk_count as f32 / probe_len as f32 } else { 0.0 };
    let cap_floor = if cjk_share > 0.3 { 40 } else { CHAR_CAP_MIN };
    let base = sentence_char_cap(player_width, orig_size);
    let char_cap = cap_floor.max((base as f32 * if cjk_share > 0.3 { 0.55 } else { 1.0 }).round() as usize);
    let word_cap = 18.max((char_cap as f32 / 4.0).round() as usize);

    let mut s = 0usize;
    let mut words = 0usize;
    let mut chars = 0usize;
    let mut max_pause: i64 = -1;
    let mut max_pause_at: isize = -1;
    let mut i = 0usize;
    while i < list.len() {
        let c = &list[i];
        words += wc(&c.text);
        chars += c.text.chars().count() + 1;
        let is_last = i == list.len() - 1;
        // clamp: defends against a corrupt lastOff earlier than the cue start
        let anchor = c.start.max(c.last_off);
        // the pause is only a sentence break if lastOff is a WORD clock
        let has_word_clock = anchor.saturating_sub(c.start) >= 120;
        let pause: i64 = if is_last { i64::MAX } else { list[i + 1].start as i64 - anchor as i64 };

        if is_last || manual_track || (has_word_clock && pause > PAUSE_BREAK_MS as i64) || ends_sentence(&c.text) {
            push_group(list, s, i, &mut groups, &mut to_group);
            s = i + 1;
            words = 0;
            chars = 0;
            max_pause = -1;
            max_pause_at = -1;
            i += 1;
            continue;
        }
        if has_word_clock && pause > max_pause {
            max_pause = pause;
            max_pause_at = i as isize;
        }
        let next = &list[i + 1];
        if words + wc(&next.text) > word_cap || chars + next.text.chars().count() > char_cap {
            // over cap: cut at the best pause inside this group, then replay
            let cut = if max_pause_at >= s as isize { max_pause_at as usize } else { i };
            push_group(list, s, cut, &mut groups, &mut to_group);
            s = cut + 1;
            words = 0;
            chars = 0;
            max_pause = -1;
            max_pause_at = -1;
            i = cut + 1;
            continue;
        }
        i += 1;
    }
    (groups, to_group)
}

/// One unit per cue (sentence mode off).
pub fn single_cue_groups(list: &[Cue]) -> (Vec<Group>, Vec<usize>) {
    let groups = list
        .iter()
        .enumerate()
        .map(|(i, c)| Group { start_idx: i, end_idx: i, text: c.text.clone(), start: c.start, end: c.end })
        .collect::<Vec<_>>();
    (groups, (0..list.len()).collect())
}

// ───────────────────────── text stitching ─────────────────────────

fn join_rule(out: &str, part: &str) -> bool {
    let last = out.chars().last().unwrap_or(' ');
    let first = part.chars().next().unwrap_or(' ');
    let a = last.is_ascii_alphanumeric() || last == ')' || last == ']';
    let b = first.is_ascii_alphanumeric() || first == '(' || first == '[';
    a && b
}

/// Join one sentence's ORIGINAL fragments. Scrolling ASR windows overlap, so
/// consecutive cues can repeat the tail of the one before: drop the overlap
/// (word-level first, then character-level for scripts without spaces).
pub fn span_original_text(cues: &[Cue], span: &Group) -> String {
    let mut out = String::new();
    for k in span.start_idx..=span.end_idx {
        let Some(c) = cues.get(k) else { continue };
        let part = c.text.trim();
        if part.is_empty() {
            continue;
        }
        if out.is_empty() {
            out = part.to_string();
            continue;
        }
        if out.ends_with(part) {
            continue; // verbatim repeat
        }
        let a: Vec<&str> = out.split_whitespace().collect();
        let b: Vec<&str> = part.split_whitespace().collect();
        let mut ov = 0usize;
        let max_n = a.len().min(b.len()).min(10);
        for n in (1..=max_n).rev() {
            if a[a.len() - n..].join(" ").to_lowercase() == b[..n].join(" ").to_lowercase() {
                ov = n;
                break;
            }
        }
        if ov > 0 {
            let rest = b[ov..].join(" ");
            if rest.is_empty() {
                continue;
            }
            out.push(' ');
            out.push_str(&rest);
            continue;
        }
        let oc: Vec<char> = out.chars().collect();
        let pc: Vec<char> = part.chars().collect();
        let mut ch = 0usize;
        let max_c = oc.len().min(pc.len()).min(24);
        for n in (1..=max_c).rev() {
            let tail: String = oc[oc.len() - n..].iter().collect::<String>().to_lowercase();
            let head: String = pc[..n].iter().collect::<String>().to_lowercase();
            if tail == head {
                ch = n;
                break;
            }
        }
        if ch > 0 {
            let rest: String = pc[ch..].iter().collect();
            if rest.is_empty() {
                continue;
            }
            out.push_str(&rest);
        } else {
            if join_rule(&out, part) {
                out.push(' ');
            }
            out.push_str(part);
        }
    }
    out.trim().to_string()
}

/// Closest translation cue to `start` within tolerance (misaligned tlang).
pub fn nearest_tcue<'a>(tcues: &'a [Cue], start_ms: u64) -> Option<&'a Cue> {
    let mut best: Option<&Cue> = None;
    let mut best_delta = u64::MAX;
    for tc in tcues {
        let d = tc.start.abs_diff(start_ms);
        if d < best_delta {
            best_delta = d;
            best = Some(tc);
        }
    }
    best.filter(|b| best_delta <= NEAREST_TCUE_TOLERANCE_MS && !b.text.is_empty())
}

/// Join one sentence's TLANG fragments: aligned pairs ride on the cues,
/// misaligned ones are matched by timestamp.
pub fn tlang_span_text(cues: &[Cue], span: &Group, aligned: bool, tcue_list: &[Cue]) -> String {
    let mut out = String::new();
    for k in span.start_idx..=span.end_idx {
        let Some(c) = cues.get(k) else { continue };
        let raw: String = if aligned {
            c.trans.clone()
        } else {
            nearest_tcue(tcue_list, c.start).map(|t| t.text.clone()).unwrap_or_default()
        };
        // a "translation" identical to its original adds nothing
        let part = if !raw.is_empty() && raw.trim() == c.text.trim() { String::new() } else { raw };
        if part.is_empty() {
            continue;
        }
        if out.ends_with(&part) {
            continue; // a fragment repeated verbatim says nothing new
        }
        if out.is_empty() {
            out = part;
            continue;
        }
        if join_rule(&out, &part) {
            out.push(' ');
        }
        out.push_str(&part);
    }
    out
}

fn is_mark(c: char) -> bool {
    c.is_ascii_punctuation()
        || matches!(
            c,
            '。' | '、' | '，' | '．' | '！' | '？' | '：' | '；' | '…' | '—' | '–' | '·'
                | '「' | '」' | '『' | '』' | '《' | '》' | '〈' | '〉' | '（' | '）' | '【' | '】'
                | '“' | '”' | '‘' | '’' | '‥' | '〜' | '～'
        )
}

/// A line carrying nothing but punctuation beside real words is the stranded
/// tail of a sentence YouTube already translated in the previous cue — not a
/// translation of the words next to it. "♪" is a symbol, not a mark.
pub fn is_stranded_mark(trans: &str, orig: &str) -> bool {
    let t = trans.trim();
    !t.is_empty()
        && t.chars().all(|c| is_mark(c) || c.is_whitespace())
        && orig.chars().any(|c| c.is_alphanumeric())
}

// ───────────────────────── network: caption tracks ─────────────────────────

/// Build the `tlang` variant of a json3 caption URL (forces `fmt=json3`,
/// drops any stray `tlang`). Mirrors `buildUrl` in the extension's inject.js.
pub fn build_tlang_url(base: &str, target: &str) -> String {
    // String surgery rather than a URL round-trip: the signature/pot params are
    // already percent-encoded and must reach YouTube byte for byte.
    let (head, query) = match base.split_once('?') {
        Some((h, q)) => (h, q),
        None => (base, ""),
    };
    let mut pairs: Vec<String> = query
        .split('&')
        .filter(|p| !p.is_empty() && !p.starts_with("tlang=") && !p.starts_with("fmt="))
        .map(str::to_string)
        .collect();
    pairs.push("fmt=json3".into());
    pairs.push(format!("tlang={}", map_tlang(target)));
    format!("{head}?{}", pairs.join("&"))
}

/// Fetch a json3 track (the original one, or a `tlang` translation).
pub fn fetch_json3(url: &str) -> Result<Vec<Cue>, TranslateError> {
    let payload = http::get_json(url).map_err(|e| TranslateError::netfail(e.to_string()))?;
    Ok(parse_json3(&payload))
}

/// Fetch a `tlang` track, keeping the HTTP status for rate-limit handling.
pub fn fetch_tlang(base_json3_url: &str, target: &str) -> Result<Vec<Cue>, u16> {
    let url = build_tlang_url(base_json3_url, target);
    match http::get_json_status(&url) {
        Ok((status, payload)) if status == 200 => Ok(parse_json3(&payload)),
        Ok((status, _)) => Err(status),
        Err(_) => Err(0),
    }
}

// ───────────────────────── network: translation engines ─────────────────────────

fn letter_count(s: &str) -> usize {
    s.chars().filter(|c| c.is_ascii_alphabetic()).count()
}

/// gtx sometimes returns a PARTIAL translation: leading sentences translated,
/// the tail echoed in the source language. Transient; retry once.
fn looks_partial(out: &str, text: &str, target: &str) -> bool {
    if !(target.starts_with("zh") || target.starts_with("ja") || target.starts_with("ko")) {
        return false;
    }
    let in_l = letter_count(text);
    in_l >= 20 && letter_count(out) >= (in_l as f32 * 0.35) as usize
}

/// Keyless Google Translate endpoint (`translate_a/single`), one text per call.
pub fn gtx_translate(text: &str, target: &str) -> Result<String, TranslateError> {
    gtx_translate_attempt(text, target, false)
}

fn gtx_translate_attempt(text: &str, target: &str, retry: bool) -> Result<String, TranslateError> {
    let url = format!(
        "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl={}&dt=t&q={}",
        http::urlencode(target),
        http::urlencode(text)
    );
    let (status, data) = http::get_json_status_timeout(&url, std::time::Duration::from_secs(GTX_TIMEOUT_SECS))
        .map_err(|_| TranslateError::netfail("translate fetch failed"))?;
    if matches!(status, 429 | 403 | 503) {
        return Err(TranslateError::limited(format!("translate http {status}")));
    }
    if !(200..300).contains(&status) {
        return Err(TranslateError::other(format!("translate http {status}")));
    }
    let mut out = String::new();
    if let Some(segments) = data.get(0).and_then(Value::as_array) {
        for seg in segments {
            if let Some(s) = seg.get(0).and_then(Value::as_str) {
                out.push_str(s);
            }
        }
    }
    let out = out.trim().to_string();
    if !out.is_empty() && !retry && looks_partial(&out, text, target) {
        std::thread::sleep(std::time::Duration::from_millis(400));
        return gtx_translate_attempt(text, target, true);
    }
    Ok(out)
}

/// Parse a numbered batch reply ("1|你好\n2|世界") into `n` translations.
/// Returns None when the numbering is broken so the caller can fall back to
/// per-line requests.
pub fn parse_numbered_batch(text: &str, n: usize) -> Option<Vec<String>> {
    if n == 0 {
        return Some(Vec::new());
    }
    let mut out = vec![String::new(); n];
    let mut seen = vec![false; n];
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((head, rest)) = line.split_once('|') else { continue };
        let Ok(idx) = head.trim().parse::<usize>() else { continue };
        if idx == 0 || idx > n {
            continue;
        }
        if seen[idx - 1] {
            return None;
        }
        let rest = rest.trim();
        if rest.is_empty() {
            continue;
        }
        out[idx - 1] = rest.to_string();
        seen[idx - 1] = true;
    }
    if seen.iter().all(|&b| b) {
        Some(out)
    } else {
        None
    }
}

/// Translate several short lines in one keyless request using a "N|text"
/// numbering protocol; falls back to one request per line when the endpoint
/// mangles the numbering. Used by the danmaku pipeline (up to 10 lines/call).
pub fn gtx_translate_batch(texts: &[String], target: &str) -> Result<Vec<String>, TranslateError> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    if texts.len() == 1 {
        return Ok(vec![gtx_translate(&texts[0], target)?]);
    }
    let joined: String = texts
        .iter()
        .enumerate()
        .map(|(i, t)| format!("{}|{}", i + 1, t.replace(['\n', '\r'], " ")))
        .collect::<Vec<_>>()
        .join("\n");
    if let Ok(out) = gtx_translate(&joined, target) {
        if let Some(v) = parse_numbered_batch(&out, texts.len()) {
            return Ok(v);
        }
    }
    let mut out = Vec::with_capacity(texts.len());
    for t in texts {
        out.push(gtx_translate(t, target)?);
    }
    Ok(out)
}

fn llm_prompt(target: &str) -> String {
    format!(
        "You translate video subtitles. Translate the user's text into {}.\n\
         Rules:\n\
         - Output only the translation, without quotes, notes or markdown.\n\
         - Keep names, numbers and code as-is. Natural spoken register, no honorific padding.",
        target_language_name(target)
    )
}

/// OpenAI-compatible `/chat/completions` with the user's own key (DeepSeek,
/// OpenAI, Gemini's OpenAI endpoint, or any compatible base URL).
pub fn llm_translate(text: &str, target: &str, base_url: &str, model: &str, key: &str) -> Result<String, TranslateError> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() || model.trim().is_empty() {
        return Err(TranslateError::other("missing API base URL or model"));
    }
    let endpoint = format!("{base}/chat/completions");
    let body = json!({
        "model": model.trim(),
        "messages": [
            { "role": "system", "content": llm_prompt(target) },
            { "role": "user", "content": text },
        ],
        "temperature": 0.2,
        "stream": false,
    });
    let key = key.trim();
    let auth = if key.is_empty() { String::new() } else { format!("Bearer {key}") };
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if !auth.is_empty() {
        headers.push(("Authorization", auth.as_str()));
    }
    // post_json_status keeps HTTP error statuses for rate-limit detection.
    let (status, data) = http::post_json_status_timeout(
        &endpoint,
        &body,
        &headers,
        std::time::Duration::from_secs(LLM_TIMEOUT_SECS),
    )
    .map_err(|e| TranslateError::netfail(format!("llm fetch failed: {e}")))?;
    if matches!(status, 429 | 503) {
        return Err(TranslateError::limited(format!("llm http {status}")));
    }
    if status >= 400 {
        let detail: String = data.to_string().chars().take(160).collect();
        return Err(TranslateError::other(format!("llm http {status}: {detail}")));
    }
    let message = data.pointer("/choices/0/message");
    let content = message.and_then(|m| m.get("content")).and_then(Value::as_str).unwrap_or("").trim();
    if content.is_empty() {
        if message.and_then(|m| m.get("reasoning_content")).is_some() {
            return Err(TranslateError::other("llm answered with reasoning only"));
        }
        return Err(TranslateError::other("llm returned an empty answer"));
    }
    let mut out = content.to_string();
    // unwrap a fenced block, then a leading "1|" numbering the model may add
    if out.starts_with("```") {
        let inner = out.trim_matches('`');
        out = inner.lines().skip_while(|l| l.starts_with('`') || l.trim().is_empty()).collect::<Vec<_>>().join("\n");
    }
    let out = out.trim().trim_start_matches(|c: char| c.is_ascii_digit() || c == '|').trim();
    Ok(out.to_string())
}

/// Run one translation job on a worker thread.
pub fn run_job(job: &Job) -> Result<String, TranslateError> {
    match job.kind {
        JobKind::Gtx => gtx_translate(&job.text, &job.target),
        JobKind::Llm => llm_translate(&job.text, &job.target, &job.base_url, &job.model, &job.key),
        JobKind::Local => local_mt::translate(&job.text, &job.target, &crate::store::settings_snapshot()).map_err(TranslateError::other),
    }
}

// ───────────────────────── runtime state ─────────────────────────

/// The whole bilingual-subtitle state for the current track.
#[derive(Clone, Debug)]
pub struct DualState {
    /// bumped on every reset / new track; stale async results are dropped
    pub epoch: u64,
    /// bumped whenever anything visible changes (overlay text, panel rows)
    pub revision: u64,
    pub video_id: String,
    pub track_idx: Option<usize>,
    pub track_key: String,
    /// json3 URL of the source track (re-used for the tlang retry)
    pub source_url: String,
    pub manual: bool,
    pub same_lang: bool,
    /// Some(true) = tlang aligned by event order, Some(false) = misaligned
    /// (timestamp matching), None = no tlang data (machine translation path)
    pub aligned: Option<bool>,
    pub cues: Vec<Cue>,
    pub tcue_list: Vec<Cue>,
    pub groups: Vec<Group>,
    pub cue_to_group: Vec<usize>,
    /// displayed original text of each unit (overlap-stitched)
    pub orig_texts: Vec<String>,
    pub sentence_mode: bool,
    /// machine translations per unit; "" is the echo marker (source == target)
    pub trans: HashMap<usize, String>,
    pub inflight: HashSet<usize>,
    pub failed: HashSet<usize>,
    pub active: Option<usize>,
    pub shown_orig: String,
    pub shown_trans: String,
    pending_since: Option<Instant>,
    pub loaded: bool,
    pub loading: bool,
    pub error: Option<String>,
    pub engine: String,
    pub target_lang: String,
    /// the machine (gtx/byo) path is active for this track
    pub machine: bool,
    /// auto mode: gtx network-failed enough times to retry YouTube's track
    pub tlang_retry: bool,
    pub net_fails: u32,
    pub tlang_failed_status: u16,
    /// extra wait the worker must honour before the next request (rate-limit
    /// backoff); reset to 0 on success
    pub cooldown_ms: u64,
    /// width / font size the groups were built with
    cap_width: f32,
    cap_size: f32,
}

impl Default for DualState {
    fn default() -> Self {
        Self {
            epoch: 0,
            revision: 0,
            video_id: String::new(),
            track_idx: None,
            track_key: String::new(),
            source_url: String::new(),
            manual: false,
            same_lang: false,
            aligned: None,
            cues: Vec::new(),
            tcue_list: Vec::new(),
            groups: Vec::new(),
            cue_to_group: Vec::new(),
            orig_texts: Vec::new(),
            sentence_mode: true,
            trans: HashMap::new(),
            inflight: HashSet::new(),
            failed: HashSet::new(),
            active: None,
            shown_orig: String::new(),
            shown_trans: String::new(),
            pending_since: None,
            loaded: false,
            loading: false,
            error: None,
            engine: "auto".into(),
            target_lang: "zh-CN".into(),
            machine: false,
            tlang_retry: false,
            net_fails: 0,
            tlang_failed_status: 0,
            cooldown_ms: 0,
            cap_width: 1100.0,
            cap_size: 22.0,
        }
    }
}

impl DualState {
    /// Drop everything and invalidate in-flight work (new video / track / off).
    pub fn reset(&mut self) {
        let epoch = self.epoch.wrapping_add(1);
        let revision = self.revision.wrapping_add(1);
        *self = Self { epoch, revision, ..Self::default() };
    }

    /// Invalidate in-flight work without clearing the revision counter.
    pub fn begin_load(&mut self, video_id: &str, track_idx: usize, track_key: &str) -> u64 {
        self.reset();
        self.epoch = self.epoch.wrapping_add(1);
        self.video_id = video_id.to_string();
        self.track_idx = Some(track_idx);
        self.track_key = track_key.to_string();
        self.loading = true;
        self.epoch
    }

    pub fn is_ready(&self) -> bool {
        self.loaded && !self.groups.is_empty()
    }

    /// Adopt a freshly fetched track. `tlang` is the raw `tlang` response, if
    /// one was asked for: aligned by event order before the cues are sorted,
    /// exactly like the extension's `produceCues`.
    #[allow(clippy::too_many_arguments)]
    pub fn adopt(
        &mut self,
        epoch: u64,
        track_lang: &str,
        manual: bool,
        mut cues: Vec<Cue>,
        tlang: Option<Result<Vec<Cue>, u16>>,
        s: &Settings,
        cap_width: f32,
    ) {
        if epoch != self.epoch {
            return; // stale fetch
        }
        self.loading = false;
        self.manual = manual;
        self.engine = s.dual_engine.clone();
        self.target_lang = s.dual_target_lang.clone();
        self.same_lang = is_same_lang(track_lang, &self.target_lang);
        self.tlang_failed_status = 0;
        self.net_fails = 0;
        self.tlang_retry = false;

        if self.same_lang {
            self.aligned = None;
            self.machine = false;
        } else {
            match tlang {
                Some(Ok(tcues)) if !tcues.is_empty() => {
                    let aligned = cues.len() == tcues.len();
                    if aligned {
                        for (i, c) in cues.iter_mut().enumerate() {
                            c.trans = tcues.get(i).map(|t| t.text.clone()).unwrap_or_default();
                        }
                    } else {
                        self.tcue_list = tcues;
                    }
                    self.aligned = Some(aligned);
                    self.machine = false;
                    // Track-level echo detection: an aligned "translation" that
                    // repeats the original on every cue means the track already
                    // speaks the target language.
                    if aligned
                        && cues.iter().any(|c| !c.trans.is_empty())
                        && cues.iter().all(|c| c.trans.is_empty() || c.trans.trim() == c.text.trim())
                    {
                        self.same_lang = true;
                    }
                }
                Some(Err(status)) => {
                    self.aligned = None;
                    self.tlang_failed_status = status;
                    // auto falls back to machine translation; tlang-only has none
                    self.machine = self.engine == "auto";
                }
                _ => {
                    self.aligned = None;
                    // gtx / byo (and auto when no tlang was fetched): machine
                    // path from the start; tlang-only has no translation line
                    self.machine = self.engine != "tlang";
                }
            }
        }
        // Sort the single cue array AFTER pairing translations onto the cues.
        cues.sort_by_key(|c| c.start);
        self.cues = cues;
        compute_cue_ends(&mut self.cues);
        self.loaded = !self.cues.is_empty();
        if !self.loaded {
            self.error = Some("No captions in this track".into());
        }
        self.cap_width = cap_width;
        self.cap_size = s.dual_orig_size as f32;
        self.rebuild_groups(s.dual_sentence_mode);
        self.revision = self.revision.wrapping_add(1);
    }

    /// Rebuild the display units (sentence mode / font size changed).
    pub fn rebuild_groups(&mut self, sentence_mode: bool) {
        self.sentence_mode = sentence_mode;
        let (groups, to_group) = if sentence_mode {
            compute_sentence_groups(&self.cues, self.manual, self.cap_width, self.cap_size)
        } else {
            single_cue_groups(&self.cues)
        };
        self.orig_texts = groups.iter().map(|g| span_original_text(&self.cues, g)).collect();
        self.groups = groups;
        self.cue_to_group = to_group;
        self.active = None;
        self.shown_orig.clear();
        self.shown_trans.clear();
        self.pending_since = None;
        self.trans.clear();
        self.inflight.clear();
        self.failed.clear();
        self.revision = self.revision.wrapping_add(1);
    }

    /// Rebuild after the original line's font size changed (the character cap
    /// depends on it). Keeps the active unit and its translation cache.
    pub fn rebuild_for_style(&mut self, s: &Settings) {
        let size = s.dual_orig_size as f32;
        if (size - self.cap_size).abs() < 0.01 && s.dual_sentence_mode == self.sentence_mode {
            return;
        }
        let same_mode = s.dual_sentence_mode == self.sentence_mode;
        self.cap_size = size;
        if same_mode {
            // same grouping rules, new cap: rebuild and remap the cache by text
            let old = std::mem::take(&mut self.groups);
            let old_trans = self.trans.clone();
            let (groups, to_group) = compute_sentence_groups(&self.cues, self.manual, self.cap_width, self.cap_size);
            self.orig_texts = groups.iter().map(|g| span_original_text(&self.cues, g)).collect();
            let mut trans = HashMap::new();
            for (i, g) in groups.iter().enumerate() {
                if let Some(prev) = old.iter().position(|o| o.text == g.text) {
                    if let Some(v) = old_trans.get(&prev) {
                        trans.insert(i, v.clone());
                    }
                }
            }
            self.trans = trans;
            self.groups = groups;
            self.cue_to_group = to_group;
            self.active = None;
            self.shown_orig.clear();
            self.shown_trans.clear();
            self.pending_since = None;
            self.inflight.clear();
            self.failed.clear();
            self.revision = self.revision.wrapping_add(1);
        } else {
            let sentence_mode = s.dual_sentence_mode;
            self.rebuild_groups(sentence_mode);
        }
    }

    /// Second chance for YouTube's track (auto mode after gtx keeps failing).
    pub fn apply_tlang(&mut self, epoch: u64, result: Result<Vec<Cue>, u16>, s: &Settings) -> bool {
        if epoch != self.epoch || self.aligned.is_some() {
            return false;
        }
        match result {
            Ok(tcues) if !tcues.is_empty() => {
                let aligned = self.cues.len() == tcues.len();
                if aligned {
                    for (i, c) in self.cues.iter_mut().enumerate() {
                        c.trans = tcues.get(i).map(|t| t.text.clone()).unwrap_or_default();
                    }
                } else {
                    self.tcue_list = tcues;
                }
                self.aligned = Some(aligned);
                self.machine = false;
                self.tlang_failed_status = 0;
                if aligned
                    && self.cues.iter().any(|c| !c.trans.is_empty())
                    && self.cues.iter().all(|c| c.trans.is_empty() || c.trans.trim() == c.text.trim())
                {
                    self.same_lang = true;
                }
                self.refresh_active(s);
                self.revision = self.revision.wrapping_add(1);
                true
            }
            Err(status) => {
                self.tlang_failed_status = status;
                false
            }
            Ok(_) => false,
        }
    }

    // ── unit resolution ──

    /// The unit playing at `t_ms`, holding it up to `SENTENCE_HOLD_MS` across
    /// the sub-second holes ASR windows leave between sentences.
    pub fn unit_at(&self, t_ms: u64) -> Option<usize> {
        let at = self.groups.partition_point(|g| g.start <= t_ms);
        if at == 0 {
            return None;
        }
        let i = at - 1;
        if t_ms <= self.groups[i].end.saturating_add(SENTENCE_HOLD_MS) {
            Some(i)
        } else {
            None
        }
    }

    fn machine_trans(&self, i: usize) -> Trans {
        if !self.machine {
            return Trans::None;
        }
        match self.trans.get(&i) {
            Some(v) if v.is_empty() => Trans::SameLang,
            Some(v) => Trans::Text(v.clone()),
            None if self.failed.contains(&i) => Trans::None,
            None => Trans::Pending,
        }
    }

    /// Resolve the translation line for unit `i`.
    pub fn unit_trans(&self, i: usize) -> Trans {
        let Some(g) = self.groups.get(i) else { return Trans::None };
        if self.same_lang {
            return Trans::SameLang;
        }
        match self.aligned {
            Some(true) => {
                let single = g.start_idx == g.end_idx;
                if single {
                    let c = &self.cues[g.start_idx];
                    if c.trans.is_empty() {
                        return Trans::None;
                    }
                    if is_stranded_mark(&c.trans, &c.text) {
                        return Trans::Hold;
                    }
                    if c.trans.trim() == c.text.trim() {
                        return Trans::SameLang;
                    }
                    return Trans::Text(c.trans.trim().to_string());
                }
                let whole = tlang_span_text(&self.cues, g, true, &[]);
                if !whole.is_empty() { Trans::Text(whole) } else { Trans::None }
            }
            Some(false) => {
                let whole = tlang_span_text(&self.cues, g, false, &self.tcue_list);
                if !whole.is_empty() {
                    return Trans::Text(whole);
                }
                let first = &self.cues[g.start_idx];
                if let Some(m) = nearest_tcue(&self.tcue_list, first.start) {
                    if is_stranded_mark(&m.text, &first.text) {
                        return Trans::Hold;
                    }
                    if m.text.trim() == first.text.trim() {
                        return Trans::SameLang;
                    }
                    return Trans::Text(m.text.clone());
                }
                self.machine_trans(i)
            }
            None => self.machine_trans(i),
        }
    }

    pub fn unit_orig(&self, i: usize) -> &str {
        self.orig_texts.get(i).map(String::as_str).unwrap_or("")
    }

    fn render_trans(&self, i: usize, show_original: bool, prev: &str) -> String {
        match self.unit_trans(i) {
            Trans::Text(t) => t,
            Trans::SameLang => {
                if show_original {
                    String::new()
                } else {
                    self.unit_orig(i).to_string()
                }
            }
            Trans::Pending => {
                // Keep the previous translation while the answer is on its way;
                // if it still has not arrived after the grace period the line
                // goes blank (single original line) instead of a "…" bubble.
                if self.pending_since.is_some_and(|s| s.elapsed().as_millis() as u64 >= PENDING_CLEAR_MS) {
                    String::new()
                } else {
                    prev.to_string()
                }
            }
            Trans::Hold => prev.to_string(),
            Trans::None => String::new(),
        }
    }

    /// Advance the playback clock. Returns true when something visible changed.
    pub fn tick(&mut self, t_secs: f64, show_original: bool) -> bool {
        if !self.loaded || self.groups.is_empty() {
            if self.active.is_some() || !self.shown_orig.is_empty() || !self.shown_trans.is_empty() {
                self.active = None;
                self.shown_orig.clear();
                self.shown_trans.clear();
                self.pending_since = None;
                self.revision = self.revision.wrapping_add(1);
                return true;
            }
            return false;
        }
        let t_ms = (t_secs.max(0.0) * 1000.0) as u64;
        match self.unit_at(t_ms) {
            None => {
                if self.active.is_some() || !self.shown_orig.is_empty() || !self.shown_trans.is_empty() {
                    self.active = None;
                    self.shown_orig.clear();
                    self.shown_trans.clear();
                    self.pending_since = None;
                    self.revision = self.revision.wrapping_add(1);
                    return true;
                }
                false
            }
            Some(i) => {
                if self.active == Some(i) {
                    // a pending sentence stops holding the previous translation
                    // once the grace period is over
                    if self.unit_trans(i) == Trans::Pending
                        && !self.shown_trans.is_empty()
                        && self.pending_since.is_some_and(|s| s.elapsed().as_millis() as u64 >= PENDING_CLEAR_MS)
                    {
                        self.shown_trans.clear();
                        self.revision = self.revision.wrapping_add(1);
                        return true;
                    }
                    return false;
                }
                self.active = Some(i);
                self.failed.remove(&i); // a failed unit is retried when it becomes active
                self.pending_since = Some(Instant::now());
                let orig_now = self.unit_orig(i).to_string();
                let prev = self.shown_trans.clone();
                let trans_now = self.render_trans(i, show_original, &prev);
                self.shown_orig = orig_now;
                self.shown_trans = trans_now;
                self.revision = self.revision.wrapping_add(1);
                true
            }
        }
    }

    /// Recompute the painted translation of the active unit (a result arrived,
    /// or a style/setting changed). Returns true when the text changed.
    pub fn refresh_active(&mut self, s: &Settings) -> bool {
        let Some(i) = self.active else { return false };
        let next = self.render_trans(i, s.dual_show_original, &self.shown_trans);
        let next_orig = self.unit_orig(i).to_string();
        let changed = next != self.shown_trans || next_orig != self.shown_orig;
        if changed {
            self.shown_trans = next;
            self.shown_orig = next_orig;
            self.revision = self.revision.wrapping_add(1);
        }
        changed
    }

    // ── translation jobs ──

    fn needs_machine(&self, i: usize) -> bool {
        self.machine
            && !self.trans.contains_key(&i)
            && !self.inflight.contains(&i)
            && !self.failed.contains(&i)
    }

    fn make_job(&mut self, i: usize, s: &Settings) -> Option<Job> {
        let g = self.groups.get(i)?;
        if g.text.trim().is_empty() {
            return None;
        }
        self.inflight.insert(i);
        Some(Job {
            epoch: self.epoch,
            unit: i,
            text: g.text.clone(),
            target: self.target_lang.clone(),
            kind: match s.dual_engine.as_str() {
                "byo" => JobKind::Llm,
                "local" => JobKind::Local,
                _ => JobKind::Gtx,
            },
            base_url: s.dual_byo_base_url.clone(),
            model: s.dual_byo_model.clone(),
            key: s.dual_byo_key.clone(),
        })
    }

    /// Next translation to run. The watched sentence jumps the queue; when it
    /// is already cached the worker keeps translating forward from the playhead
    /// through the rest of the track (and wraps around to earlier sentences),
    /// so whatever the viewer reaches next is already cached instead of
    /// arriving a sentence late.
    pub fn next_job(&mut self, s: &Settings) -> Option<Job> {
        if !self.loaded || self.same_lang || !self.machine || self.groups.is_empty() {
            return None;
        }
        let start = self.active.unwrap_or(0).min(self.groups.len() - 1);
        if self.needs_machine(start) {
            return self.make_job(start, s);
        }
        for i in start + 1..self.groups.len() {
            if self.needs_machine(i) {
                return self.make_job(i, s);
            }
        }
        for i in 0..start {
            if self.needs_machine(i) {
                return self.make_job(i, s);
            }
        }
        None
    }

    /// Apply a finished translation job. Returns true when visible text changed.
    pub fn finish_job(&mut self, job: &Job, result: Result<String, TranslateError>, s: &Settings) -> bool {
        if job.epoch != self.epoch {
            return false;
        }
        self.inflight.remove(&job.unit);
        match result {
            Ok(text) => {
                let text = text.trim().to_string();
                if text.is_empty() {
                    self.failed.insert(job.unit);
                    return false;
                }
                self.net_fails = 0;
                self.cooldown_ms = 0;
                // gtx echoing the whole sentence back (source == target) must
                // not be painted next to the original: cache "" as echo marker
                let value = if text == job.text.trim() { String::new() } else { text };
                self.trans.insert(job.unit, value);
                let changed = self.refresh_active(s);
                self.revision = self.revision.wrapping_add(1);
                changed
            }
            Err(e) => {
                if e.netfail {
                    self.net_fails += 1;
                    self.cooldown_ms = 300;
                    if self.engine == "auto" && self.net_fails >= GTX_FALLBACK_FAILS && self.aligned.is_none() && !self.tlang_retry {
                        self.tlang_retry = true;
                    }
                    self.failed.insert(job.unit);
                } else if e.rate_limited {
                    // the endpoint answered: it is reachable, just busy. Back
                    // off and keep the unit queued so it retries instead of
                    // leaving the sentence untranslated.
                    self.net_fails = 0;
                    self.cooldown_ms = if self.cooldown_ms == 0 { 1500 } else { (self.cooldown_ms * 2).min(15_000) };
                } else {
                    self.cooldown_ms = 200;
                    self.failed.insert(job.unit);
                }
                // drop a stale previous translation once the unit is settled
                self.refresh_active(s)
            }
        }
    }

    /// Take the "retry YouTube's track" flag set by repeated network failures.
    pub fn take_tlang_retry(&mut self) -> bool {
        std::mem::take(&mut self.tlang_retry)
    }

    // ── subtitle list panel ──

    /// Rows for the subtitle list: time code, original, translation. Rows past
    /// `PANEL_MAX_ROWS` are dropped (an hour of ASR is a few thousand of them).
    #[cfg(test)]
    pub fn panel_rows(&self, s: &Settings) -> Vec<PanelRow> {
        let n = self.groups.len().min(PANEL_MAX_ROWS);
        self.panel_rows_range(0, n, s)
    }

    /// Only rows `[start, end)` — the list panel renders just its visible
    /// window, so it must not clone thousands of strings on every repaint.
    pub fn panel_rows_range(&self, start: usize, end: usize, s: &Settings) -> Vec<PanelRow> {
        let n = self.groups.len().min(PANEL_MAX_ROWS);
        let start = start.min(n);
        let end = end.min(n);
        let mut rows = Vec::with_capacity(end.saturating_sub(start));
        for i in start..end {
            let g = &self.groups[i];
            let orig = self.orig_texts.get(i).cloned().unwrap_or_else(|| g.text.clone());
            let trans = match self.unit_trans(i) {
                Trans::Text(t) => t,
                Trans::SameLang => {
                    if s.dual_show_original { String::new() } else { orig.clone() }
                }
                _ => String::new(),
            };
            rows.push(PanelRow { start: g.start, orig, trans, active: self.active == Some(i) });
        }
        rows
    }
}

#[derive(Clone, Debug, Default)]
pub struct PanelRow {
    pub start: u64,
    pub orig: String,
    pub trans: String,
    pub active: bool,
}

/// `mm:ss` (or `h:mm:ss`) for panel time codes, like the extension's `panelTime`.
pub fn panel_time(ms: u64) -> String {
    let sec = ms / 1000;
    let (h, m, s) = (sec / 3600, (sec % 3600) / 60, sec % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start: u64, dur: u64, text: &str, last_off: u64) -> Cue {
        Cue { start, dur, end: start + dur, text: text.into(), trans: String::new(), last_off }
    }

    fn settings() -> Settings {
        Settings::default()
    }

    #[test]
    fn json3_parses_word_clock_and_strips_speaker_marks() {
        let payload = json!({
            "events": [
                { "tStartMs": 1000, "dDurationMs": 2000, "segs": [
                    { "utf8": ">>", "tOffsetMs": 0 },
                    { "utf8": "Hello ", "tOffsetMs": 0 },
                    { "utf8": "world", "tOffsetMs": 450 },
                    { "utf8": "\n", "tOffsetMs": 1900 }
                ]},
                { "tStartMs": 3000, "segs": [{ "utf8": "   " }] },
                { "tStartMs": 4000, "dDurationMs": 0, "segs": [{ "utf8": "Next" }] }
            ]
        });
        let cues = parse_json3(&payload);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "Hello world");
        assert_eq!(cues[0].last_off, 1450, "blank segs must not inflate the word clock");
        assert_eq!(cues[1].text, "Next");
        assert_eq!(cues[1].last_off, 4000);
    }

    #[test]
    fn zero_duration_cues_extend_to_the_next_start() {
        let mut cues = vec![cue(0, 0, "a", 0), cue(500, 1000, "b", 500), cue(2000, 0, "c", 2000)];
        compute_cue_ends(&mut cues);
        assert_eq!(cues[0].end, 500);
        assert_eq!(cues[1].end, 1500);
        assert_eq!(cues[2].end, 3000);
    }

    #[test]
    fn same_language_detection_matches_the_extension() {
        assert!(is_same_lang("en-US", "en"));
        assert!(is_same_lang("zh-CN", "zh-Hans"));
        assert!(!is_same_lang("zh-CN", "zh-TW"), "Hans <-> Hant is a real translation");
        assert!(!is_same_lang("zh", "zh-CN"));
        assert!(!is_same_lang("en", "zh-CN"));
        assert!(is_same_lang("iw", "he"));
        assert_eq!(map_tlang("zh-CN"), "zh-Hans");
        assert_eq!(map_tlang("zh-TW"), "zh-Hant");
        assert_eq!(map_tlang("ja"), "ja");
    }

    #[test]
    fn rolling_fragments_stitch_without_repeating_overlap() {
        let cues = vec![
            cue(0, 1000, "Fish and chips is so", 900),
            cue(800, 1000, "so cute. I saw some of", 1700),
            cue(1600, 1000, "some of them", 2500),
        ];
        let g = Group { start_idx: 0, end_idx: 2, text: "x".into(), start: 0, end: 2600 };
        assert_eq!(span_original_text(&cues, &g), "Fish and chips is so cute. I saw some of them");
    }

    #[test]
    fn char_overlap_works_for_unspaced_scripts() {
        let cues = vec![cue(0, 1000, "现在我整天", 900), cue(900, 1000, "整天都会想着这件事", 1800)];
        let g = Group { start_idx: 0, end_idx: 1, text: "x".into(), start: 0, end: 1900 };
        assert_eq!(span_original_text(&cues, &g), "现在我整天都会想着这件事");
    }

    #[test]
    fn sentence_groups_break_on_word_clock_pauses_and_punctuation() {
        let cues = vec![
            cue(0, 2000, "Hello there", 1900),
            cue(2000, 1500, "how are you", 3400),
            cue(6000, 1500, "Second sentence.", 7400),
            cue(7600, 1000, "Third", 8500),
        ];
        let (groups, to_group) = compute_sentence_groups(&cues, false, 1100.0, 22.0);
        // 1.9s -> 2.0s gap is 100ms (not a break); 3.4s -> 6.0s is 2.6s (break);
        // punctuation ends a sentence; the last cue is always its own group.
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].text, "Hello there how are you");
        assert_eq!(groups[1].text, "Second sentence.");
        assert_eq!(groups[2].text, "Third");
        assert_eq!(to_group, vec![0, 0, 1, 2]);
    }

    #[test]
    fn a_cue_without_a_word_clock_does_not_break_on_its_gap() {
        // lastOff == start on tracks whose segs carry no tOffsetMs: the "pause"
        // spans the whole cue and is a false signal.
        let cues = vec![
            cue(0, 3000, "Fish and chips is so cute.", 0),
            cue(4000, 3000, "I saw some of them", 4000),
        ];
        let (groups, _) = compute_sentence_groups(&cues, false, 1100.0, 22.0);
        // punctuation still ends the first one, but the second stays whole
        assert_eq!(groups.len(), 2);
    }

    #[test]
    fn manual_tracks_never_merge_cues() {
        let cues = vec![cue(0, 1000, "Oye,", 0), cue(1000, 1500, "Si hay algo más allá,", 1000)];
        let (groups, _) = compute_sentence_groups(&cues, true, 1100.0, 22.0);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].text, "Oye,");
    }

    #[test]
    fn cjk_tracks_get_a_smaller_character_cap() {
        let latin: Vec<Cue> = (0..10).map(|i| cue(i * 1000, 900, "some words here now", i * 1000 + 800)).collect();
        let cjk: Vec<Cue> = (0..10).map(|i| cue(i * 1000, 900, "现在我整天都会想着这件事", i * 1000 + 800)).collect();
        let (gl, _) = compute_sentence_groups(&latin, false, 1100.0, 22.0);
        let (gc, _) = compute_sentence_groups(&cjk, false, 1100.0, 22.0);
        assert!(gl.len() >= 1 && gc.len() >= 1);
        assert!(sentence_char_cap(1100.0, 22.0) >= CHAR_CAP_MIN);
        assert!(sentence_char_cap(100.0, 22.0) == CHAR_CAP_MIN);
        assert!(sentence_char_cap(100_000.0, 22.0) == CHAR_CAP_MAX);
    }

    #[test]
    fn stranded_marks_and_dedupe() {
        assert!(is_stranded_mark("。", "around the world every year."));
        assert!(is_stranded_mark("...", "some words"));
        assert!(is_stranded_mark("……", "some words"));
        assert!(!is_stranded_mark("♪", "music cue"));
        assert!(!is_stranded_mark("……", "..."), "a real translation of ...");
        assert!(!is_stranded_mark("。", "。"));
    }

    #[test]
    fn tlang_span_joins_fragments_and_drops_echoes() {
        let mut cues = vec![
            cue(0, 1000, "Hello", 900),
            cue(1000, 1000, "world", 1900),
            cue(2000, 1000, "again", 2900),
        ];
        cues[0].trans = "你好".into();
        cues[1].trans = "世界".into();
        cues[2].trans = "again".into(); // echo of its own original
        let g = Group { start_idx: 0, end_idx: 2, text: "x".into(), start: 0, end: 3000 };
        assert_eq!(tlang_span_text(&cues, &g, true, &[]), "你好世界");
    }

    #[test]
    fn misaligned_tlang_matches_by_timestamp() {
        let cues = vec![cue(0, 1000, "Hello", 900), cue(1000, 1000, "world", 1900)];
        let tcues = vec![cue(100, 900, "你好", 100), cue(1050, 900, "世界", 1050)];
        let g = Group { start_idx: 0, end_idx: 1, text: "x".into(), start: 0, end: 2000 };
        assert_eq!(tlang_span_text(&cues, &g, false, &tcues), "你好世界");
        assert_eq!(nearest_tcue(&tcues, 5000).map(|c| c.text.as_str()), None);
    }

    #[test]
    fn unit_clock_holds_across_short_holes() {
        let mut state = DualState::default();
        let mut cues = vec![cue(0, 1000, "one", 900), cue(1500, 1000, "two", 2400)];
        cues.sort_by_key(|c| c.start);
        compute_cue_ends(&mut cues);
        state.cues = cues;
        state.loaded = true;
        state.same_lang = true;
        state.rebuild_groups(true);
        assert_eq!(state.unit_at(1000 + 400), Some(0), "400ms hole stays on the sentence");
        assert_eq!(state.unit_at(3400), Some(1), "held up to 900ms after the sentence ends");
        assert_eq!(state.unit_at(3500), None);
    }

    #[test]
    fn state_adopts_aligned_tlang_and_renders_sentence_text() {
        let s = settings();
        let mut state = DualState::default();
        let epoch = state.begin_load("vid", 0, "key");
        let cues = vec![cue(0, 1000, "Hello", 900), cue(1000, 1000, "world", 1900)];
        let tcues = vec![cue(0, 1000, "你好", 0), cue(1000, 1000, "世界", 0)];
        state.adopt(epoch, "en", false, cues, Some(Ok(tcues)), &s, 1100.0);
        assert!(state.is_ready());
        assert_eq!(state.aligned, Some(true));
        assert_eq!(state.unit_trans(0), Trans::Text("你好世界".into()));
        assert!(state.tick(0.2, true));
        assert_eq!(state.shown_orig, "Hello world");
        assert_eq!(state.shown_trans, "你好世界");
        // unchanged clock does not repaint
        assert!(!state.tick(0.4, true));
    }

    #[test]
    fn state_machine_translation_caches_and_marks_echoes() {
        let mut s = settings();
        s.dual_engine = "gtx".into();
        let mut state = DualState::default();
        let epoch = state.begin_load("vid", 0, "key");
        let cues = vec![cue(0, 2000, "Hello world", 1900)];
        state.adopt(epoch, "en", false, cues, None, &s, 1100.0);
        assert!(state.machine);
        assert!(state.tick(0.5, true));
        let job = state.next_job(&s).expect("active unit asks for a translation");
        assert_eq!(job.unit, 0);
        assert_eq!(job.text, "Hello world");
        let changed = state.finish_job(&job, Ok("你好世界".into()), &s);
        assert!(changed);
        assert_eq!(state.shown_trans, "你好世界");
        // echo: the translation equals the original -> same-language rendering
        let mut state2 = DualState::default();
        let epoch = state2.begin_load("vid", 0, "key");
        state2.adopt(epoch, "en", false, vec![cue(0, 2000, "Hello", 1900)], None, &s, 1100.0);
        state2.tick(0.1, true);
        let job = state2.next_job(&s).unwrap();
        state2.finish_job(&job, Ok("Hello".into()), &s);
        assert_eq!(state2.unit_trans(0), Trans::SameLang);
        assert_eq!(state2.shown_trans, "");
    }

    #[test]
    fn same_language_track_needs_no_translation() {
        let mut s = settings();
        s.dual_target_lang = "zh-CN".into();
        let mut state = DualState::default();
        let epoch = state.begin_load("vid", 0, "key");
        state.adopt(epoch, "zh-CN", false, vec![cue(0, 2000, "你好", 1900)], None, &s, 1100.0);
        assert!(state.same_lang);
        assert!(!state.machine);
        assert!(state.next_job(&s).is_none());
        state.tick(0.1, true);
        assert_eq!(state.shown_orig, "你好");
        assert_eq!(state.shown_trans, "", "original line already carries the text");
    }

    #[test]
    fn auto_falls_back_to_gtx_when_tlang_fails() {
        let s = settings();
        let mut state = DualState::default();
        let epoch = state.begin_load("vid", 0, "key");
        state.adopt(epoch, "en", false, vec![cue(0, 2000, "Hello", 1900)], Some(Err(429)), &s, 1100.0);
        assert!(state.machine, "auto retries with gtx");
        assert_eq!(state.tlang_failed_status, 429);
        // tlang-only keeps no translation line
        let mut s2 = settings();
        s2.dual_engine = "tlang".into();
        let mut state2 = DualState::default();
        let epoch = state2.begin_load("vid", 0, "key");
        state2.adopt(epoch, "en", false, vec![cue(0, 2000, "Hello", 1900)], Some(Err(403)), &s2, 1100.0);
        assert!(!state2.machine);
    }

    #[test]
    fn panel_rows_carry_time_original_and_translation() {
        let mut s = settings();
        s.dual_engine = "gtx".into();
        let mut state = DualState::default();
        let epoch = state.begin_load("vid", 0, "key");
        let cues = vec![cue(0, 2000, "Hello", 1900), cue(3000, 2000, "World", 4900)];
        state.adopt(epoch, "en", false, cues, None, &s, 1100.0);
        let job = {
            state.tick(0.1, true);
            state.next_job(&s).unwrap()
        };
        state.finish_job(&job, Ok("你好".into()), &s);
        let rows = state.panel_rows(&s);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].start, 0);
        assert_eq!(rows[0].orig, "Hello");
        assert_eq!(rows[0].trans, "你好");
        assert!(rows[0].active);
        assert_eq!(rows[1].trans, "");
        assert_eq!(panel_time(65_000), "01:05");
        assert_eq!(panel_time(3_665_000), "1:01:05");
    }

    #[test]
    fn tlang_url_rewrites_fmt_and_tlang() {
        let url = build_tlang_url("https://www.youtube.com/api/timedtext?v=abc&lang=en&fmt=json3&tlang=fr", "zh-CN");
        assert!(url.contains("fmt=json3"));
        assert!(url.contains("tlang=zh-Hans"));
        assert!(!url.contains("tlang=fr"));
        assert!(url.contains("lang=en"));
    }

    #[test]
    fn gtx_partial_detection_only_for_cjk_targets() {
        assert!(looks_partial("你好 hello world this is still english text here", "hello world this is still english text here", "zh-CN"));
        assert!(!looks_partial("你好世界，这是完整的中文翻译内容，没有英文残留", "hello world this is a test sentence", "zh-CN"));
        assert!(!looks_partial("hello", "hello", "fr"));
    }

    #[test]
    fn worker_prefetches_the_whole_track_ahead_of_the_playhead() {
        let mut s = settings();
        s.dual_engine = "gtx".into();
        let mut state = DualState::default();
        let epoch = state.begin_load("vid", 0, "key");
        let cues: Vec<Cue> = (0..20).map(|i| cue(i * 3000, 2500, &format!("Sentence {i}"), i * 3000 + 2400)).collect();
        state.adopt(epoch, "en", false, cues, None, &s, 1100.0);
        state.tick(0.1, true);
        let mut jobs = Vec::new();
        while let Some(job) = state.next_job(&s) {
            jobs.push(job.unit);
            state.finish_job(&job, Ok(format!("译文 {}", job.unit)), &s);
        }
        // active first, then every remaining sentence in order — no 4-sentence window
        assert_eq!(jobs, (0..20).collect::<Vec<_>>());
        assert_eq!(state.trans.len(), 20);
    }

    #[test]
    fn active_sentence_jumps_the_prefetch_queue() {
        let mut s = settings();
        s.dual_engine = "gtx".into();
        let mut state = DualState::default();
        let epoch = state.begin_load("vid", 0, "key");
        let cues: Vec<Cue> = (0..10).map(|i| cue(i * 3000, 2500, &format!("Sentence {i}"), i * 3000 + 2400)).collect();
        state.adopt(epoch, "en", false, cues, None, &s, 1100.0);
        state.tick(0.1, true); // active 0
        let j0 = state.next_job(&s).unwrap();
        state.finish_job(&j0, Ok("零".into()), &s);
        let j1 = state.next_job(&s).unwrap();
        assert_eq!(j1.unit, 1, "prefetch moves forward");
        // jump to sentence 7: it must be served next, before the prefetch continues
        state.tick(7.0 * 3.0 + 0.5, true);
        let j = state.next_job(&s).unwrap();
        assert_eq!(j.unit, 7);
    }

    #[test]
    fn rate_limit_backs_off_and_retries_instead_of_dropping_the_sentence() {
        let mut s = settings();
        s.dual_engine = "gtx".into();
        let mut state = DualState::default();
        let epoch = state.begin_load("vid", 0, "key");
        state.adopt(epoch, "en", false, vec![cue(0, 2000, "Hello", 1900)], None, &s, 1100.0);
        state.tick(0.1, true);
        let job = state.next_job(&s).unwrap();
        let limited = TranslateError { netfail: false, rate_limited: true, message: "429".into() };
        state.finish_job(&job, Err(limited), &s);
        assert_eq!(state.cooldown_ms, 1500);
        assert!(!state.failed.contains(&0), "rate-limited sentence stays queued");
        let again = state.next_job(&s).unwrap();
        assert_eq!(again.unit, 0);
        state.finish_job(&again, Ok("你好".into()), &s);
        assert_eq!(state.cooldown_ms, 0);
        assert_eq!(state.trans.get(&0).map(String::as_str), Some("你好"));
    }

    #[test]
    fn numbered_batch_parses_and_rejects_broken_replies() {
        assert_eq!(
            parse_numbered_batch("1|你好\n2|世界\n3|再见", 3),
            Some(vec!["你好".to_string(), "世界".to_string(), "再见".to_string()])
        );
        assert_eq!(parse_numbered_batch("1|你好\n世界", 2), None);
        assert_eq!(parse_numbered_batch("1|你好\n1|重复\n2|世界", 2), None);
        assert_eq!(parse_numbered_batch(" 1 | 你好 \n 2 | 世界 ", 2), Some(vec!["你好".to_string(), "世界".to_string()]));
    }

    #[test]
    fn two_network_failures_ask_for_the_youtube_track_again() {
        let s = settings(); // auto
        let mut state = DualState::default();
        let epoch = state.begin_load("vid", 0, "key");
        state.adopt(epoch, "en", false, vec![cue(0, 2000, "Hello", 1900), cue(3000, 2000, "World", 4900)], Some(Err(0)), &s, 1100.0);
        assert!(state.machine);
        state.tick(0.1, true);
        let j = state.next_job(&s).unwrap();
        let netfail = TranslateError { netfail: true, rate_limited: false, message: "timeout".into() };
        state.finish_job(&j, Err(netfail.clone()), &s);
        assert!(!state.take_tlang_retry());
        let j2 = state.next_job(&s).unwrap();
        state.finish_job(&j2, Err(netfail), &s);
        assert!(state.take_tlang_retry(), "auto mode retries tlang after two network failures");
    }
}
