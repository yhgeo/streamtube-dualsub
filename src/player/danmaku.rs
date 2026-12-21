//! Danmaku (barrage comments) on top of the player: YouTube live chat and
//! live chat replay, with optional translation from the shared engines.
//!
//! Everything is driven by the video clock (`Player::time`), so danmaku pause
//! and seek with the video. Replay items carry `ts_ms` from YouTube's
//! `videoOffsetTimeMsec`; live items are stamped with the current time when
//! they arrive and wait up to [`LIVE_GATE_MS`] for a translation.

use crate::api::types::ChatMessage;
use crate::store::Settings;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

/// How long a live danmaku waits for its translation before showing the
/// original text alone.
pub const LIVE_GATE_MS: u64 = 500;
/// How long a paid (Super Chat) message stays pinned at the top.
pub const PAID_HOLD_SECS: f64 = 6.0;
/// Max lines per batch translation request.
pub const BATCH_MAX: usize = 10;
/// Minimum horizontal gap between two scrolling danmaku in the same lane.
const LANE_GAP_PX: f32 = 28.0;
/// Replay prefetch window: keep fetching until the queue covers this far ahead.
pub const REPLAY_AHEAD_MS: u64 = 60_000;

#[derive(Clone, Debug, Default)]
pub struct DanmakuItem {
    pub author: String,
    pub text: String,
    pub paid: Option<String>,
    pub ts_ms: u64,
    pub enqueued: Option<Instant>,
}

#[derive(Clone, Debug)]
pub enum ActiveKind {
    Scroll { lane: usize, start_t: f64, dur: f64, w_px: f32 },
    Fixed { slot: usize, start_t: f64, dur: f64, w_px: f32 },
}

#[derive(Clone, Debug)]
pub struct ActiveDanmaku {
    pub author: String,
    pub text: String,
    pub paid: Option<String>,
    /// translation was already available when it was emitted; late answers do
    /// not flip a danmaku that is already rolling on screen
    pub translated: bool,
    pub kind: ActiveKind,
}

/// One danmaku ready to paint: positions in player-local logical pixels.
#[derive(Clone, Debug)]
pub struct DanmakuDraw {
    pub text: String,
    pub trans: Option<String>,
    pub author: String,
    pub paid: Option<String>,
    pub x: f32,
    pub y: f32,
    pub alpha: f32,
}

#[derive(Clone, Debug, Default)]
pub struct DanmakuState {
    pub epoch: u64,
    pub replay: bool,
    pub source_ready: bool,
    pub error: Option<String>,
    pub loaded: bool,
    /// Replay items not yet due, sorted by `ts_ms`.
    pub replay_queue: VecDeque<DanmakuItem>,
    /// Live items waiting for the translation gate or the density cap.
    pub live_queue: VecDeque<DanmakuItem>,
    pub active: Vec<ActiveDanmaku>,
    pub trans_cache: HashMap<String, String>,
    pub inflight: HashSet<String>,
    pub failed: HashSet<String>,
    seen: HashSet<String>,
    lane_free: Vec<f64>,
    fixed_free: Vec<f64>,
    density_sec: i64,
    density_count: u32,
    last_time: Option<f64>,
    /// bumped on a seek so the fetch loops can restart at the new position
    pub seek_gen: u64,
    /// replay continuation owned by the fetch loop
    pub replay_initial: Option<String>,
    pub replay_token: Option<String>,
    pub replay_exhausted: bool,
    pub rev: u64,
}

impl DanmakuState {
    pub fn reset(&mut self) {
        let e = self.epoch.wrapping_add(1);
        *self = DanmakuState { epoch: e, ..Default::default() };
    }

    pub fn begin_source(&mut self, replay: bool, initial_token: Option<String>) -> u64 {
        self.reset();
        self.replay = replay;
        self.replay_initial = initial_token.clone();
        self.replay_token = initial_token;
        self.epoch
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_empty() && self.live_queue.is_empty() && self.replay_queue.is_empty()
    }

    fn remember(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return true;
        }
        if self.seen.contains(id) {
            return false;
        }
        if self.seen.len() > 4000 {
            self.seen.clear();
        }
        self.seen.insert(id.to_string());
        true
    }

    pub fn push_live(&mut self, msgs: Vec<ChatMessage>, now_ms: u64) {
        let mut changed = false;
        for m in msgs {
            let text = m.text.trim().to_string();
            if text.is_empty() || !self.remember(&m.id) {
                continue;
            }
            if let Some(hit) = crate::player::danmaku_dict::lookup(&text) {
                self.trans_cache.entry(text.clone()).or_insert_with(|| hit.to_string());
            }
            self.live_queue.push_back(DanmakuItem {
                author: m.author,
                text,
                paid: m.paid,
                ts_ms: now_ms,
                enqueued: Some(Instant::now()),
            });
            changed = true;
        }
        if changed {
            self.loaded = true;
            self.rev = self.rev.wrapping_add(1);
        }
    }

    pub fn push_replay(&mut self, items: Vec<(u64, ChatMessage)>) {
        let mut changed = false;
        for (ts_ms, m) in items {
            let text = m.text.trim().to_string();
            if text.is_empty() || !self.remember(&m.id) {
                continue;
            }
            if let Some(hit) = crate::player::danmaku_dict::lookup(&text) {
                self.trans_cache.entry(text.clone()).or_insert_with(|| hit.to_string());
            }
            self.replay_queue.push_back(DanmakuItem {
                author: m.author,
                text,
                paid: m.paid,
                ts_ms,
                enqueued: None,
            });
            changed = true;
        }
        if changed {
            self.replay_queue.make_contiguous().sort_by_key(|i| i.ts_ms);
            self.loaded = true;
            self.rev = self.rev.wrapping_add(1);
        }
    }

    /// Replay prefetch: keep fetching until the queue covers `now + REPLAY_AHEAD_MS`.
    pub fn replay_needs_fetch(&self, now_ms: u64) -> bool {
        if self.replay_exhausted || self.replay_token.is_none() {
            return false;
        }
        let covered = self.replay_queue.back().map(|i| i.ts_ms).unwrap_or(0);
        covered < now_ms + REPLAY_AHEAD_MS
    }

    /// (ready, total) for danmaku about to appear: live queue plus replay
    /// items due in the next 30 seconds that already have a cached translation.
    pub fn queue_stats(&self, now_ms: u64) -> (usize, usize) {
        let mut ready = 0usize;
        let mut total = 0usize;
        for it in &self.live_queue {
            total += 1;
            if self.trans_cache.contains_key(&it.text) {
                ready += 1;
            }
        }
        let until = now_ms.saturating_add(30_000);
        for it in &self.replay_queue {
            if it.ts_ms >= now_ms.saturating_sub(500) && it.ts_ms <= until {
                total += 1;
                if self.trans_cache.contains_key(&it.text) {
                    ready += 1;
                }
            }
        }
        (ready, total)
    }

    /// Collect a batch of unique texts to translate: live items first, then
    /// the nearest replay items, then active danmaku whose translation is late.
    #[cfg(test)]
    pub fn next_trans_batch(&mut self, s: &Settings) -> Vec<String> {
        self.next_trans_batch_limited(s, BATCH_MAX)
    }

    /// Like `next_trans_batch` but at most `max` texts; the local ONNX engine
    /// asks for one text at a time so every answer is applied immediately
    /// instead of waiting for a whole batch of sequential inferences.
    pub fn next_trans_batch_limited(&mut self, s: &Settings, max: usize) -> Vec<String> {
        let max = max.max(1).min(BATCH_MAX);
        let mut out: Vec<String> = Vec::new();
        if !s.danmaku_enabled || !s.danmaku_translate || s.danmaku_mode == "orig" {
            return out;
        }
        {
            let consider = |text: &str, out: &mut Vec<String>| {
                if out.len() >= max || out.iter().any(|t| t == text) {
                    return;
                }
                if !needs_translation(text, s)
                    || self.trans_cache.contains_key(text)
                    || self.inflight.contains(text)
                    || self.failed.contains(text)
                {
                    return;
                }
                out.push(text.to_string());
            };
            for it in &self.live_queue {
                consider(&it.text, &mut out);
                if out.len() >= max {
                    break;
                }
            }
            if out.len() < max {
                for it in &self.replay_queue {
                    consider(&it.text, &mut out);
                    if out.len() >= max {
                        break;
                    }
                }
            }
            if out.len() < max {
                for it in &self.active {
                    consider(&it.text, &mut out);
                    if out.len() >= max {
                        break;
                    }
                }
            }
        }
        for t in &out {
            self.inflight.insert(t.clone());
        }
        out
    }

    pub fn apply_translations(&mut self, pairs: Vec<(String, String)>) {
        let mut changed = false;
        for (orig, trans) in pairs {
            self.inflight.remove(&orig);
            let t = trans.trim().to_string();
            if t.is_empty() {
                self.failed.insert(orig);
                continue;
            }
            // an echo of the original is not worth a second line
            let value = if t == orig.trim() { String::new() } else { t };
            self.trans_cache.insert(orig, value);
            changed = true;
        }
        if changed {
            self.rev = self.rev.wrapping_add(1);
        }
    }

    pub fn fail_translations(&mut self, texts: Vec<String>) {
        for t in texts {
            self.inflight.remove(&t);
            self.failed.insert(t);
        }
    }

    pub fn trans_for(&self, text: &str) -> Option<&str> {
        self.trans_cache.get(text).map(String::as_str).filter(|t| !t.is_empty())
    }

    fn live_should_wait(&self, item: &DanmakuItem, s: &Settings) -> bool {
        if !s.danmaku_translate || s.danmaku_mode == "orig" {
            return false;
        }
        if !needs_translation(&item.text, s) {
            return false;
        }
        if self.trans_cache.contains_key(&item.text) || self.failed.contains(&item.text) {
            return false;
        }
        let gate = if s.danmaku_engine == "local" { 1200 } else { LIVE_GATE_MS };
        item.enqueued.is_some_and(|t| (t.elapsed().as_millis() as u64) < gate)
    }

    fn blocked(text: &str, s: &Settings) -> bool {
        let lower = text.to_lowercase();
        s.danmaku_blocked
            .split([',', '，', '\n', ';', '；'])
            .map(|w| w.trim().to_lowercase())
            .any(|w| !w.is_empty() && lower.contains(&w))
    }

    fn display_width(&self, item: &DanmakuItem, s: &Settings, font_px: f32) -> f32 {
        let trans = if s.danmaku_mode == "orig" { None } else { self.trans_for(&item.text) };
        let mut w = match s.danmaku_mode.as_str() {
            "orig" => est_text_width(&item.text, font_px),
            "both" => {
                let a = est_text_width(&item.text, font_px);
                let b = trans.map(|t| est_text_width(t, font_px * 0.78)).unwrap_or(0.0);
                a.max(b)
            }
            _ => trans.map(|t| est_text_width(t, font_px)).unwrap_or_else(|| est_text_width(&item.text, font_px)),
        };
        if s.danmaku_show_username && !item.author.is_empty() {
            w += est_text_width(&item.author, font_px) + font_px * 0.5;
        }
        w.max(font_px * 2.0)
    }

    fn try_emit(&mut self, item: DanmakuItem, now_secs: f64, view_w: f32, view_h: f32, font_px: f32, s: &Settings) {
        if Self::blocked(&item.text, s) {
            return;
        }
        let paid = item.paid.is_some();
        if !paid && self.active.len() >= s.danmaku_max_onscreen.clamp(5, 120) as usize {
            return;
        }
        let sec = now_secs.floor() as i64;
        if sec != self.density_sec {
            self.density_sec = sec;
            self.density_count = 0;
        }
        if !paid && self.density_count >= s.danmaku_density.clamp(1, 100) {
            return;
        }
        let line_h = line_height(font_px, s);
        let w_px = self.display_width(&item, s, font_px);
        if paid {
            let existing = self.fixed_free.iter().position(|&free| free <= now_secs);
            let slot = match existing {
                Some(slot) => slot,
                None if self.fixed_free.len() < 3 => {
                    self.fixed_free.push(0.0);
                    self.fixed_free.len() - 1
                }
                None => return,
            };
            self.fixed_free[slot] = now_secs + PAID_HOLD_SECS;
            let translated = self.trans_for(&item.text).is_some();
            self.active.push(ActiveDanmaku {
                author: item.author,
                text: item.text,
                paid: item.paid,
                translated,
                kind: ActiveKind::Fixed { slot, start_t: now_secs, dur: PAID_HOLD_SECS, w_px },
            });
            self.density_count += 1;
            self.rev = self.rev.wrapping_add(1);
            return;
        }
        let area_h = view_h * (s.danmaku_area.clamp(10, 100) as f32 / 100.0);
        let lanes = ((area_h - 8.0) / line_h).floor().max(1.0) as usize;
        if self.lane_free.len() < lanes {
            self.lane_free.resize(lanes, 0.0);
        }
        let Some(lane) = (0..lanes).find(|&l| self.lane_free[l] <= now_secs) else { return };
        let speed = (view_w * 0.12 * (s.danmaku_speed.clamp(20, 300) as f32 / 100.0)).max(20.0) as f64;
        let dur = (view_w as f64 + w_px as f64) / speed;
        self.lane_free[lane] = now_secs + (w_px as f64 + LANE_GAP_PX as f64) / speed;
        let translated = self.trans_for(&item.text).is_some();
        self.active.push(ActiveDanmaku {
            author: item.author,
            text: item.text,
            paid: item.paid,
            translated,
            kind: ActiveKind::Scroll { lane, start_t: now_secs, dur, w_px },
        });
        self.density_count += 1;
        self.rev = self.rev.wrapping_add(1);
    }

    /// Advance the danmaku clock. Returns true when something visible changed.
    pub fn tick(&mut self, now_secs: f64, view_w: f32, view_h: f32, font_px: f32, s: &Settings) -> bool {
        let rev_before = self.rev;
        if view_w <= 0.0 || view_h <= 0.0 {
            return false;
        }
        // a jump in the clock means a seek: drop what is on screen
        if let Some(prev) = self.last_time {
            if (now_secs - prev).abs() > 2.5 {
                self.active.clear();
                self.lane_free.clear();
                self.fixed_free.clear();
                self.live_queue.clear();
                self.replay_queue.clear();
                // Forget seen message ids: after a seek the replay server hands
                // out the same messages again (arrow-key seeks land inside the
                // prefetched window, or back on already watched chat) and they
                // must be shown again instead of being deduplicated away.
                self.seen.clear();
                self.seek_gen = self.seek_gen.wrapping_add(1);
                self.rev = self.rev.wrapping_add(1);
            }
        }
        self.last_time = Some(now_secs);

        // prune finished danmaku
        let now = now_secs;
        self.active.retain(|a| match &a.kind {
            ActiveKind::Scroll { start_t, dur, .. } => {
                let elapsed = now - start_t;
                elapsed >= -0.5 && elapsed < *dur
            }
            ActiveKind::Fixed { start_t, dur, .. } => {
                let elapsed = now - start_t;
                elapsed >= -0.5 && elapsed < *dur
            }
        });

        // replay: emit everything due
        loop {
            let due = self.replay_queue.front().is_some_and(|i| (i.ts_ms as f64 / 1000.0) <= now_secs);
            if !due {
                break;
            }
            let item = self.replay_queue.pop_front().unwrap();
            self.try_emit(item, now_secs, view_w, view_h, font_px, s);
        }

        // live: hold for the translation gate, then emit in order
        loop {
            let wait = match self.live_queue.front() {
                Some(front) => self.live_should_wait(front, s),
                None => break,
            };
            if wait {
                break;
            }
            let item = self.live_queue.pop_front().unwrap();
            self.try_emit(item, now_secs, view_w, view_h, font_px, s);
        }
        self.rev != rev_before
    }

    /// Positions of everything on screen at `now_secs`.
    pub fn draw_list(&self, now_secs: f64, view_w: f32, s: &Settings, font_px: f32) -> Vec<DanmakuDraw> {
        let line_h = line_height(font_px, s);
        let mut out = Vec::with_capacity(self.active.len());
        for a in &self.active {
            let (x, y, alpha) = match &a.kind {
                ActiveKind::Scroll { lane, start_t, dur, w_px } => {
                    let progress = ((now_secs - start_t) / dur.max(0.01)).clamp(0.0, 1.0);
                    let x = (view_w as f64 - progress * (view_w as f64 + *w_px as f64)) as f32;
                    let y = *lane as f32 * line_h + 8.0;
                    (x, y, 1.0f32)
                }
                ActiveKind::Fixed { slot, start_t, dur, w_px } => {
                    let elapsed = now_secs - start_t;
                    let fade = ((*dur - elapsed) / 0.5).clamp(0.0, 1.0) as f32;
                    let x = ((view_w as f64 - *w_px as f64) / 2.0).max(0.0) as f32;
                    let y = *slot as f32 * line_h + 8.0;
                    (x, y, fade)
                }
            };
            let trans = if s.danmaku_mode == "orig" || !a.translated { None } else { self.trans_for(&a.text).map(str::to_string) };
            out.push(DanmakuDraw {
                text: a.text.clone(),
                trans,
                author: a.author.clone(),
                paid: a.paid.clone(),
                x,
                y,
                alpha,
            });
        }
        out
    }
}

/// Font size in logical pixels, matching the subtitle overlay: 1:1 up to
/// 1600px, shrinking to 0.7 in narrow frames, never upscaled.
pub fn font_px(s: &Settings, view_w: f32) -> f32 {
    let k = (view_w / 1600.0).clamp(0.7, 1.0);
    s.danmaku_font_size.clamp(12, 64) as f32 * k
}

pub fn line_height(font_px: f32, s: &Settings) -> f32 {
    if s.danmaku_mode == "both" {
        font_px * 1.25 + font_px * 0.78 * 1.2
    } else {
        font_px * 1.45
    }
}

pub fn needs_translation(text: &str, s: &Settings) -> bool {
    if !s.danmaku_translate || s.danmaku_mode == "orig" {
        return false;
    }
    // nothing to translate for emoji-only / punctuation-only messages
    text.chars().any(|c| c.is_alphanumeric())
}

/// Rough rendered width: CJK/full-width glyphs are about one em, Latin about
/// 0.56 em. Used for lane timing and centring, so an estimate is enough.
pub fn est_text_width(text: &str, font_px: f32) -> f32 {
    let mut em = 0.0f32;
    for c in text.chars() {
        em += if c.is_whitespace() {
            0.32
        } else if (c as u32) >= 0x2E80 || c.is_ascii_punctuation() {
            1.0
        } else {
            0.56
        };
    }
    em * font_px + 8.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        let mut s = Settings::default();
        s.danmaku_enabled = true;
        s.danmaku_translate = false;
        s
    }

    fn msg(id: &str, text: &str) -> ChatMessage {
        ChatMessage { id: id.into(), text: text.into(), author: "u".into(), ..Default::default() }
    }

    #[test]
    fn replay_items_emit_at_their_timestamp_in_order() {
        let s = settings();
        let mut d = DanmakuState::default();
        d.begin_source(true, Some("t".into()));
        d.push_replay(vec![(5000, msg("b", "second")), (1000, msg("a", "first"))]);
        assert!(!d.tick(0.5, 1280.0, 720.0, 24.0, &s) || d.active.is_empty());
        assert!(d.active.is_empty());
        d.tick(1.0, 1280.0, 720.0, 24.0, &s);
        assert_eq!(d.active.len(), 1);
        assert_eq!(d.active[0].text, "first");
        // step the clock like real time-pos events (a >2.5s jump is a seek)
        d.tick(3.0, 1280.0, 720.0, 24.0, &s);
        d.tick(5.0, 1280.0, 720.0, 24.0, &s);
        assert_eq!(d.active.len(), 2);
    }

    #[test]
    fn scroll_lanes_are_reused_only_after_the_previous_tail_enters() {
        let mut s = settings();
        s.danmaku_area = 20; // few lanes
        let mut d = DanmakuState::default();
        d.begin_source(false, None);
        d.push_live(vec![msg("1", "hello world this is a long message")], 0);
        d.tick(0.0, 1280.0, 720.0, 24.0, &s);
        assert_eq!(d.active.len(), 1);
        let ActiveKind::Scroll { lane: lane0, .. } = d.active[0].kind else { panic!() };
        d.push_live(vec![msg("2", "again")], 0);
        d.tick(0.01, 1280.0, 720.0, 24.0, &s);
        // same lane is still occupied by the long first message
        let lanes: Vec<usize> = d.active.iter().filter_map(|a| match a.kind {
            ActiveKind::Scroll { lane, .. } => Some(lane),
            _ => None,
        }).collect();
        assert_eq!(lanes.len(), 2);
        assert_ne!(lanes[1], lane0, "lane {lane0} reused too early: {lanes:?}");
    }

    #[test]
    fn live_items_wait_for_translation_then_emit_after_the_gate() {
        let mut s = settings();
        s.danmaku_translate = true;
        s.danmaku_mode = "trans".into();
        let mut d = DanmakuState::default();
        d.begin_source(false, None);
        d.push_live(vec![msg("1", "hello")], 0);
        d.tick(1.0, 1280.0, 720.0, 24.0, &s);
        assert!(d.active.is_empty(), "must wait for the translation");
        assert_eq!(d.next_trans_batch(&s), vec!["hello".to_string()]);
        d.apply_translations(vec![("hello".into(), "你好".into())]);
        d.tick(1.1, 1280.0, 720.0, 24.0, &s);
        assert_eq!(d.active.len(), 1);
        assert_eq!(d.trans_for("hello"), Some("你好"));

        // no answer within the gate: show the original
        d.push_live(vec![msg("2", "late")], 0);
        d.live_queue.front_mut().unwrap().enqueued = Some(Instant::now() - std::time::Duration::from_millis(LIVE_GATE_MS + 50));
        d.tick(1.2, 1280.0, 720.0, 24.0, &s);
        assert_eq!(d.active.len(), 2);
    }

    #[test]
    fn translation_batch_is_unique_and_skips_cached() {
        let mut s = settings();
        s.danmaku_translate = true;
        let mut d = DanmakuState::default();
        d.begin_source(false, None);
        d.push_live(vec![msg("1", "hi"), msg("2", "hi"), msg("3", "yo")], 0);
        d.apply_translations(vec![("hi".into(), "嗨".into())]);
        let batch = d.next_trans_batch(&s);
        assert_eq!(batch, vec!["yo".to_string()]);
        // in flight is not requested twice
        assert!(d.next_trans_batch(&s).is_empty());
    }

    #[test]
    fn seek_clears_screen_and_bumps_seek_generation() {
        let s = settings();
        let mut d = DanmakuState::default();
        d.begin_source(true, Some("t".into()));
        d.push_replay(vec![(1000, msg("a", "one")), (20000, msg("b", "two"))]);
        d.tick(1.0, 1280.0, 720.0, 24.0, &s);
        assert_eq!(d.active.len(), 1);
        let gen0 = d.seek_gen;
        d.tick(20.0, 1280.0, 720.0, 24.0, &s);
        assert_eq!(d.seek_gen, gen0 + 1);
        // the 20s item was queued before the seek, so the queue is cleared
        d.push_replay(vec![(20500, msg("c", "three"))]);
        d.tick(20.6, 1280.0, 720.0, 24.0, &s);
        assert_eq!(d.active.len(), 1);
        assert_eq!(d.active[0].text, "three");
    }

    #[test]
    fn seek_shows_already_seen_replay_messages_again() {
        let s = settings();
        let mut d = DanmakuState::default();
        d.begin_source(true, Some("t".into()));
        d.push_replay(vec![(1000, msg("a", "one"))]);
        d.tick(1.0, 1280.0, 720.0, 24.0, &s);
        assert_eq!(d.active.len(), 1);
        // jump forward then back (arrow-key seeks); the server returns the same id
        d.tick(6.0, 1280.0, 720.0, 24.0, &s);
        d.tick(1.0, 1280.0, 720.0, 24.0, &s);
        d.push_replay(vec![(1000, msg("a", "one"))]);
        d.tick(1.1, 1280.0, 720.0, 24.0, &s);
        assert_eq!(d.active.len(), 1, "same message id must show again after a seek");
        assert_eq!(d.active[0].text, "one");
    }

    #[test]
    fn queue_stats_counts_ready_upcoming_replay_items() {
        let mut s = settings();
        s.danmaku_translate = true;
        let mut d = DanmakuState::default();
        d.begin_source(true, Some("t".into()));
        d.push_replay(vec![(5000, msg("a", "hello")), (15000, msg("b", "world")), (90000, msg("c", "far"))]);
        d.apply_translations(vec![("hello".into(), "你好".into())]);
        let (ready, total) = d.queue_stats(1000);
        assert_eq!((ready, total), (1, 2), "only the next 30s window counts, far item excluded");
    }

    #[test]
    fn paid_messages_pin_to_fixed_slots_and_drop_excess_by_density() {
        let mut s = settings();
        s.danmaku_max_onscreen = 5;
        s.danmaku_density = 2;
        let mut d = DanmakuState::default();
        d.begin_source(false, None);
        let mut paid = msg("p", "super chat");
        paid.paid = Some("¥30".into());
        d.push_live(vec![paid, msg("a", "first"), msg("b", "second")], 0);
        d.tick(0.0, 1280.0, 720.0, 24.0, &s);
        assert_eq!(d.active.len(), 2, "paid + one density slot");
        assert!(matches!(d.active[0].kind, ActiveKind::Fixed { slot: 0, .. }));
    }

    #[test]
    fn cjk_width_estimate_is_wider_than_latin() {
        let cjk = est_text_width("你好世界", 24.0);
        let latin = est_text_width("hi!!", 24.0);
        assert!(cjk > latin);
        assert!(est_text_width("", 24.0) >= 8.0);
    }

    #[test]
    fn replay_prefetch_window_asks_for_more_until_covered() {
        let mut d = DanmakuState::default();
        d.begin_source(true, Some("tok".into()));
        d.push_replay(vec![(10_000, msg("a", "one"))]);
        assert!(d.replay_needs_fetch(0));
        assert!(d.replay_needs_fetch(20_000), "only 10s buffered, window is 60s");
        d.push_replay(vec![(80_000, msg("b", "two"))]);
        assert!(!d.replay_needs_fetch(20_000), "80s covers 20s + 60s window");
        d.replay_exhausted = true;
        assert!(!d.replay_needs_fetch(0));
    }
}
