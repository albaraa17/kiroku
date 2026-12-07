//! Unified Flood Protection (`FloodGuard` / `BacklogDetector`).
//!
//! Single state machine (`Live` / `Pending` / `SkipWave` / `BacklogSession`) that
//! suppresses backlog floods (multi-line dumps, scroll replays, focus redraws) AND
//! fast-skip floods (rapid skip waves, Ctrl-skip, concatenated multi-turn dumps),
//! while guaranteeing live single-turn reading stays at 0ms and never drops real dialogue.
//!
//! Pipeline per candidate line:
//! 0. Normalise (fullwidth ASCII, ruby, control codes, speaker prefixes up to 12 chars
//!    regardless of kanji weight) into a whitespace/bracket-free matching key with
//!    segment offsets and meaningful character count.
//! 1. Stage 1 – Redraw of last emitted or currently held line -> suppress (`Redraw`).
//! 2. Stage 2 – Order-independent multi-line backlog dump (`M >= 2 && R >= 0.65`, or
//!    `M >= 3 && (R >= 0.35 || long_matches >= 3)`), with NVL cumulative tail-append
//!    safeguard so NVL page appends emit only the new trailing sentence.
//! 3. Stage 3 – Tiered single-line history replay:
//!    - Immediate suppress for `>= 14` meaningful chars, recent 1..=4 lines (`>= 6` chars),
//!      active `BacklogSession`, `SkipWave`, or 2nd repeat during `Pending`.
//!    - Brief `150ms` `Pending` hold for older `6..=13` char repeats in `Live` mode
//!      (so common slice-of-life phrases like `「おはようございます」` emit cleanly unless
//!      corroborated by a backlog scroll burst).
//!    - `<= 5` meaningful chars are immune in `Live` mode.
//! 4. Stage 4 – Structural multi-turn skip dump splitter (operates on pre-speaker-strip
//!    raw text; guards inline quotes like `「赤」「青」「黄」の三色`; narration/2-turn
//!    splitting gated strictly on `ctrl_held || in_skip_wave`).
//! 5. Stage 5 – Adaptive `SkipWave` with `flush_delay`-aware burst entry, wave
//!    continuation hysteresis, passive `Ctrl`-held support with quiet ceiling, and
//!    clean-history invariant (only actually emitted lines enter `history`).

use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::time::{Duration, Instant};

// ───────────────────────────── public types ─────────────────────────────

/// Opaque hook identity (hash of hook address / context / subcontext).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ThreadKey(pub u64);

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    /// Cleaned text ready for display / broadcast.
    pub text: String,
    /// Pre-speaker-strip raw text used for structural multi-turn detection.
    pub raw: String,
    pub thread: ThreadKey,
    pub at: Instant,
}

impl Candidate {
    pub fn new(text: impl Into<String>, thread: ThreadKey, at: Instant) -> Self {
        let s = text.into();
        Self {
            raw: s.clone(),
            text: s,
            thread,
            at,
        }
    }

    pub fn with_raw(
        raw: impl Into<String>,
        text: impl Into<String>,
        thread: ThreadKey,
        at: Instant,
    ) -> Self {
        Self {
            raw: raw.into(),
            text: text.into(),
            thread,
            at,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Nothing left after normalisation.
    Empty,
    /// Same as the last emitted / held line (focus, menu-close, backlog-close redraw).
    Redraw,
    /// Several historical lines joined inside a single backlog render.
    BacklogDump,
    /// Single-line backlog scroll replay.
    BacklogScroll,
    /// Already-read line encountered during a fast-skip wave.
    BacklogRun,
    /// Intermediate line suppressed during a rapid-fire skip wave.
    SkipBurst,
    /// Earlier turns suppressed from a single-event concatenated multi-turn skip dump.
    SkipDump,
}

impl Reason {
    pub fn is_skip(self) -> bool {
        matches!(self, Reason::SkipBurst | Reason::SkipDump)
    }
}

/// Result of feeding one event. `emit` is in display order.
#[derive(Debug, Default)]
pub struct Outcome {
    pub emit: Vec<Candidate>,
    pub suppressed: Vec<(Candidate, Reason)>,
    /// The incoming line is being held (released by a later event or `on_tick`).
    pub held: bool,
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Master Flood Protection toggle (covers both backlog and fast-skip).
    pub enabled: bool,
    /// Landing-line settle delay configured via Settings slider (default 120ms).
    pub settle_window: Duration,
    /// Active game's LunaHost `flush_delay`, used to make skip-wave hysteresis jitter-proof.
    pub flush_delay: Duration,
    pub history_cap: usize,
    pub redraw_window: Duration,
    pub backlog_timeout: Duration,
    /// Hold window for older 6..=13 char exact repeats in Live mode (catches scroll bursts
    /// without blocking legit repeated phrases like 「おはようございます」).
    pub pending_hold_window: Duration,
    pub dump_min_matches: usize,
    pub dump_min_coverage: f32,
    pub dump_high_matches: usize,
    pub dump_high_min_coverage: f32,
    pub replay_immediate_min_chars: usize,
    pub replay_recent_lines: u64,
    pub replay_recent_min_chars: usize,
    pub suppressed_ring_cap: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            settle_window: Duration::from_millis(120),
            flush_delay: Duration::from_millis(50),
            history_cap: 128,
            redraw_window: Duration::from_secs(3),
            backlog_timeout: Duration::from_secs(2),
            pending_hold_window: Duration::from_millis(150),
            dump_min_matches: 2,
            dump_min_coverage: 0.65,
            dump_high_matches: 3,
            dump_high_min_coverage: 0.35,
            replay_immediate_min_chars: 14,
            replay_recent_lines: 4,
            replay_recent_min_chars: 6,
            suppressed_ring_cap: 32,
        }
    }
}

/// Type alias emphasizing the unified role of the detector.
pub type FloodGuard = BacklogDetector;

// ───────────────────────────── normalisation ─────────────────────────────

/// Information weight: kanji 2, kana 1, other alphanumerics 0.25, punctuation/symbols 0.
fn char_weight(c: char) -> f32 {
    match c {
        '\u{4E00}'..='\u{9FFF}'
        | '\u{3400}'..='\u{4DBF}'
        | '\u{F900}'..='\u{FAFF}'
        | '々'
        | '〆' => 2.0,
        '\u{3041}'..='\u{3096}' | '\u{30A1}'..='\u{30FA}' | 'ー' | '\u{FF66}'..='\u{FF9D}' => 1.0,
        c if c.is_alphanumeric() => 0.25,
        _ => 0.0,
    }
}

fn weight_of(s: &str) -> f32 {
    s.chars().map(char_weight).sum()
}

fn meaningful_len(s: &str) -> usize {
    s.chars().filter(|&c| char_weight(c) > 0.0).count()
}

fn map_char(c: char) -> Option<char> {
    match c {
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0),
        '\u{3000}' => Some(' '),
        '\r' | '\u{2028}' | '\u{2029}' => Some('\n'),
        '\u{200B}'..='\u{200D}' | '\u{FEFF}' => None,
        '\n' | '\t' => Some(c),
        c if c.is_control() => Some('\n'),
        c => Some(c),
    }
}

/// Japanese particles / continuation punctuation that follow an inline quoted word
/// (e.g. `「赤」「青」「黄」の三色があった。`) rather than starting a new dialogue turn.
fn is_inline_quote_follower(c: char) -> bool {
    matches!(
        c,
        'の' | 'と'
            | 'が'
            | 'を'
            | 'は'
            | 'に'
            | 'で'
            | 'や'
            | 'も'
            | 'へ'
            | 'か'
            | '、'
            | '。'
            | '！'
            | '？'
            | '）'
            | ')'
            | '」'
            | '』'
    )
}

#[derive(Debug)]
struct Normalized {
    /// Matching key: no whitespace, no 「」『』, no speaker prefixes.
    key: String,
    /// Byte offset in `key` where each non-empty segment starts.
    seg_starts: Vec<usize>,
    /// Whether each segment contained dialogue quotes `「` / `『`.
    seg_quoted: Vec<bool>,
    /// Original pre-stripped text of each segment (used for lossless NVL tail extraction).
    seg_orig: Vec<String>,
    /// Speaker names explicitly extracted from `【Name】` or `Name「`.
    names: Vec<String>,
    meaningful: usize,
    weight: f32,
}

impl Normalized {
    fn seg_count(&self) -> usize {
        self.seg_starts.len()
    }
    fn seg_range(&self, i: usize) -> Range<usize> {
        let end = self.seg_starts.get(i + 1).copied().unwrap_or(self.key.len());
        self.seg_starts[i]..end
    }
}

fn normalize(raw: &str) -> Normalized {
    let has_ruby = raw.contains('《');
    let mut buf = String::with_capacity(raw.len());
    let mut orig_buf = String::with_capacity(raw.len());
    let mut in_ruby = false;
    let mut last_sig: Option<char> = None;
    let mut prev_is_close_quote = false;

    for raw_ch in raw.chars() {
        let Some(ch) = map_char(raw_ch) else { continue };
        let orig_ch = if matches!(raw_ch, '\r' | '\u{2028}' | '\u{2029}') {
            '\n'
        } else {
            raw_ch
        };
        if has_ruby {
            if ch == '《' {
                in_ruby = true;
                continue;
            }
            if in_ruby {
                if ch == '》' {
                    in_ruby = false;
                }
                continue;
            }
            if ch == '|' {
                continue;
            }
        }

        // Segment break after closing quote when followed by next non-whitespace non-particle char,
        // or between adjacent quotes 「a」「b」 -> two segments.
        if prev_is_close_quote && !ch.is_whitespace() && ch != '\n' {
            if !is_inline_quote_follower(ch) {
                buf.push('\n');
                orig_buf.push('\n');
            }
            prev_is_close_quote = false;
        } else if matches!(ch, '「' | '『') && matches!(last_sig, Some('」' | '』')) {
            buf.push('\n');
            orig_buf.push('\n');
        } else if matches!(ch, '「' | '『') {
            // Segment break between narration and dialogue:
            // e.g. "分からなかった。絵理子「..." -> split after "。" so "絵理子「..." starts a new segment.
            if let Some(last_punc_pos) = buf.rfind(['。', '！', '？', '」', '』']) {
                let punc_char_len = buf[last_punc_pos..]
                    .chars()
                    .next()
                    .map_or(0, |c| c.len_utf8());
                let after_punc = &buf[last_punc_pos + punc_char_len..];
                if !after_punc.contains('\n') {
                    let chars_after: Vec<char> =
                        after_punc.chars().filter(|c| !c.is_whitespace()).collect();
                    if chars_after.is_empty()
                        || ((1..=12).contains(&chars_after.len())
                            && !chars_after
                                .iter()
                                .any(|&c| matches!(c, '、' | '!' | '?' | '.' | ',')))
                    {
                        let split_idx = last_punc_pos + punc_char_len;
                        buf.insert(split_idx, '\n');
                        if let Some(orig_punc_pos) = orig_buf.rfind(['。', '！', '？', '」', '』'])
                        {
                            let orig_punc_len = orig_buf[orig_punc_pos..]
                                .chars()
                                .next()
                                .map_or(0, |c| c.len_utf8());
                            orig_buf.insert(orig_punc_pos + orig_punc_len, '\n');
                        }
                    }
                }
            }
        }

        if matches!(ch, '」' | '』') {
            prev_is_close_quote = true;
        } else if !ch.is_whitespace() {
            prev_is_close_quote = false;
        }

        if ch == '\n' {
            last_sig = None;
        } else if !ch.is_whitespace() {
            last_sig = Some(ch);
        }
        buf.push(ch);
        orig_buf.push(orig_ch);
    }

    let mut n = Normalized {
        key: String::new(),
        seg_starts: Vec::new(),
        seg_quoted: Vec::new(),
        seg_orig: Vec::new(),
        names: Vec::new(),
        meaningful: 0,
        weight: 0.0,
    };

    for (raw_line, orig_line) in buf.split('\n').zip(orig_buf.split('\n')) {
        let orig_trimmed = orig_line.trim();
        let mut line = raw_line.trim();
        if let Some(rest) = line.strip_prefix('【') {
            if let Some(end) = rest.find('】') {
                let name: String = rest[..end].chars().filter(|c| !c.is_whitespace()).collect();
                if !name.is_empty() && name.chars().count() <= 16 {
                    n.names.push(name);
                }
                line = rest[end + '】'.len_utf8()..].trim_start();
            }
        } else if let Some(q_idx) = line.find(['「', '『']) {
            // Unbracketed speaker name directly preceding quote (e.g. 小倉朝日「...」, 桜小路ルナ「...」)
            // Matched purely by structure (1..=12 non-punctuation chars) and only when the line
            // doesn't continue into narration after the closing quote (e.g. `彼女は急に「…」と呟いた。`).
            if q_idx > 0 && line.ends_with(['」', '』']) {
                let prefix = &line[..q_idx];
                let prefix_chars: Vec<char> =
                    prefix.chars().filter(|c| !c.is_whitespace()).collect();
                if (1..=12).contains(&prefix_chars.len())
                    && !prefix_chars.iter().any(|&c| {
                        matches!(
                            c,
                            '。' | '、' | '！' | '？' | '!' | '?' | '.' | ',' | '…' | '―' | '—'
                        )
                    })
                {
                    let name: String = prefix_chars.into_iter().collect();
                    n.names.push(name);
                    line = &line[q_idx..];
                }
            }
        } else if let Some(c_idx) = line.find(':') {
            // Colon-delimited backlog speaker prefix (e.g. `ルナ：今日は…` or `Luna: Hello…`,
            // where fullwidth `：` has already been folded to ASCII `:` by `map_char`).
            let after_colon = &line[c_idx + 1..];
            if c_idx > 0 && !after_colon.starts_with("//") {
                let prefix = &line[..c_idx];
                let prefix_chars: Vec<char> =
                    prefix.chars().filter(|c| !c.is_whitespace()).collect();
                let has_non_digit = prefix_chars.iter().any(|c| !c.is_ascii_digit());
                if (1..=12).contains(&prefix_chars.len())
                    && has_non_digit
                    && !after_colon.trim().is_empty()
                    && !prefix_chars.iter().any(|&c| {
                        matches!(
                            c,
                            '。' | '、' | '！' | '？' | '!' | '?' | '.' | ',' | '…' | '―' | '—'
                        )
                    })
                {
                    let name: String = prefix_chars.into_iter().collect();
                    n.names.push(name);
                    line = after_colon.trim_start();
                }
            }
        }
        let quoted = line.contains(['「', '『']);
        let start = n.key.len();
        n.key.extend(
            line.chars()
                .filter(|&c| !c.is_whitespace() && !matches!(c, '「' | '」' | '『' | '』')),
        );
        if n.key.len() > start {
            n.seg_starts.push(start);
            n.seg_quoted.push(quoted);
            n.seg_orig.push(orig_trimmed.to_string());
        }
    }

    n.meaningful = meaningful_len(&n.key);
    n.weight = weight_of(&n.key);
    n
}

fn extract_speaker_prefix(s: &str) -> Option<String> {
    let line = s.split('\n').next().unwrap_or("").trim();
    if let Some(rest) = line.strip_prefix('【') {
        if let Some(end) = rest.find('】') {
            let name: String = rest[..end].chars().filter(|c| !c.is_whitespace()).collect();
            let len = name.chars().count();
            if (1..=16).contains(&len) {
                return Some(name);
            }
        }
    }
    if let Some(q_idx) = line.find(['「', '『']) {
        if q_idx > 0 {
            let prefix = &line[..q_idx];
            let prefix_chars: Vec<char> =
                prefix.chars().filter(|c| !c.is_whitespace()).collect();
            if (1..=12).contains(&prefix_chars.len())
                && !prefix_chars.iter().any(|&c| {
                    matches!(
                        c,
                        '。' | '、'
                            | '！'
                            | '？'
                            | '!'
                            | '?'
                            | '.'
                            | ','
                            | '「'
                            | '」'
                            | '『'
                            | '』'
                            | '…'
                            | '―'
                            | '—'
                    )
                })
            {
                return Some(prefix_chars.into_iter().collect());
            }
        }
    }
    None
}

fn is_standalone_quoted_turn(turn: &str) -> bool {
    let t = turn.trim();
    let body = if let Some(rest) = t.strip_prefix('【') {
        match rest.find('】') {
            Some(end) => rest[end + '】'.len_utf8()..].trim_start(),
            None => t,
        }
    } else if extract_speaker_prefix(t).is_some() {
        match t.find(['「', '『']) {
            Some(idx) => &t[idx..],
            None => t,
        }
    } else {
        t
    };

    let starts_q = body.starts_with(['「', '『']);
    let ends_q = body.ends_with(['」', '』']);
    if !(starts_q && ends_q) {
        return false;
    }
    // Require >= 4 meaningful chars inside the quote so short inline words like 「赤」「青」 don't count.
    meaningful_len(body) >= 4
}

/// Structural-only splitter for single-event concatenated skip dumps (never splits by char count).
///
/// - In `Live` mode (`in_active_skip == false`): strictly requires 3+ standalone dialogue turns
///   (immune to inline quotes like `「赤」「青」「黄」の三色があった。`) OR 3+ speaker-tagged turns
///   (with >= 2 distinct speakers) OR 3+ turns with >= 2 standalone quoted turns + >= 2 speaker turns.
///   Never splits multi-paragraph NVL/ADV narration in `Live` mode!
/// - During an active skip (`in_active_skip == true`, i.e. `ctrl_held || Mode::SkipWave`):
///   also splits 2-turn `flush_delay` batches and 4+ newline-separated narration sentences.
pub fn split_multiturn_skip_dump(raw: &str, in_active_skip: bool) -> Option<(String, String)> {
    let clean_lf = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut buf = String::with_capacity(clean_lf.len() + 16);
    let mut quote_depth = 0usize;
    let mut turn_has_speaker = extract_speaker_prefix(clean_lf.trim_start()).is_some();

    for (idx, ch) in clean_lf.char_indices() {
        buf.push(ch);
        if ch == '\n' {
            quote_depth = 0;
            let rest = clean_lf[idx + ch.len_utf8()..]
                .trim_start_matches(|c: char| c.is_whitespace() && c != '\n');
            turn_has_speaker = extract_speaker_prefix(rest).is_some();
            continue;
        }
        if matches!(ch, '「' | '『') {
            quote_depth += 1;
            continue;
        }
        if matches!(ch, '」' | '』') {
            quote_depth = quote_depth.saturating_sub(1);
            if quote_depth == 0 {
                let rest = &clean_lf[idx + ch.len_utf8()..];
                let trimmed = rest.trim_start_matches(|c: char| c.is_whitespace() && c != '\n');
                if let Some(first_next) = trimmed.chars().next() {
                    if first_next != '\n' && !is_inline_quote_follower(first_next) {
                        let next_is_quote_or_bracket = matches!(first_next, '「' | '『' | '【');
                        let next_is_speaker = extract_speaker_prefix(trimmed).is_some();
                        if next_is_quote_or_bracket || next_is_speaker || turn_has_speaker {
                            buf.push('\n');
                            turn_has_speaker = next_is_speaker || first_next == '【';
                        }
                    }
                }
            }
            continue;
        }
        if quote_depth == 0 && matches!(ch, '。' | '！' | '？') {
            let rest = &clean_lf[idx + ch.len_utf8()..];
            let trimmed = rest.trim_start_matches(|c: char| c.is_whitespace() && c != '\n');
            if !trimmed.is_empty() && !trimmed.starts_with('\n') {
                let next_is_speaker = extract_speaker_prefix(trimmed).is_some();
                if trimmed.starts_with(['「', '『', '【']) || next_is_speaker {
                    buf.push('\n');
                    turn_has_speaker = next_is_speaker || trimmed.starts_with('【');
                }
            }
        }
    }

    let mut turns: Vec<&str> = Vec::new();
    let mut standalone_quoted = 0usize;
    let mut speaker_turns = 0usize;
    let mut distinct_speakers: HashSet<String> = HashSet::new();
    let mut sentence_ending_lines = 0usize;

    for line in buf.split('\n') {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if is_standalone_quoted_turn(t) {
            standalone_quoted += 1;
        }
        if let Some(sp) = extract_speaker_prefix(t) {
            speaker_turns += 1;
            distinct_speakers.insert(sp);
        }
        if t.ends_with(['。', '！', '？', '」', '』', '…']) && meaningful_len(t) >= 4 {
            sentence_ending_lines += 1;
        }
        turns.push(t);
    }

    let live_dump = (turns.len() >= 3 && standalone_quoted >= 3)
        || (speaker_turns >= 3 && distinct_speakers.len() >= 2)
        || (turns.len() >= 3 && standalone_quoted >= 2 && speaker_turns >= 2);

    let active_skip_dump = in_active_skip
        && ((turns.len() >= 2 && (standalone_quoted >= 1 || speaker_turns >= 1))
            || (turns.len() >= 4 && sentence_ending_lines >= 3));

    if !live_dump && !active_skip_dump {
        return None;
    }

    let last_turn = turns.pop()?.to_string();
    let prefix_dump = turns.join("\n");
    Some((prefix_dump, last_turn))
}

// ───────────────────────────── history ─────────────────────────────

#[derive(Debug)]
struct Entry {
    seq: u64,
    key: String,
    meaningful: usize,
    weight: f32,
}

#[derive(Debug)]
struct History {
    ring: VecDeque<Entry>,
    cap: usize,
    next_seq: u64,
}

impl History {
    fn new(cap: usize) -> Self {
        Self {
            ring: VecDeque::with_capacity(cap),
            cap,
            next_seq: 0,
        }
    }

    fn clear(&mut self) {
        self.ring.clear();
        self.next_seq = 0;
    }

    fn push(&mut self, key: String, meaningful: usize, weight: f32) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        if self.ring.len() == self.cap {
            self.ring.pop_front();
        }
        self.ring.push_back(Entry {
            seq,
            key,
            meaningful,
            weight,
        });
        seq
    }

    fn tail(&self) -> Option<u64> {
        self.ring.back().map(|e| e.seq)
    }

    fn export_keys(&self, max: usize) -> Vec<String> {
        let skip = self.ring.len().saturating_sub(max);
        self.ring.iter().skip(skip).map(|e| e.key.clone()).collect()
    }
}

// ───────────────────────────── history analysis ─────────────────────────────

#[derive(Clone, Copy, Debug)]
struct Hit {
    start: usize,
    end: usize,
    seq: u64,
    meaningful: usize,
}

#[derive(Debug, Default)]
struct HistoryMatch {
    /// Exact key matches in history (sorted by seq ascending).
    exact_seqs: Vec<u64>,
    /// Distinct non-nested historical line matches (M).
    match_count: usize,
    /// Distinct non-nested matches with >= 10 meaningful chars.
    long_match_count: usize,
    /// Union-covered meaningful chars divided by effective meaningful chars (R).
    coverage_ratio: f32,
    /// Highest history `seq` among all non-nested hits.
    max_hit_seq: Option<u64>,
    /// If `Some(text)`, this candidate is an NVL cumulative page append (`tail` + new trailing segment).
    nvl_novel_tail: Option<String>,
}

const MAX_HITS_CAP: usize = 256;

fn analyze_history(n: &Normalized, hist: &History, names: &HashSet<String>) -> HistoryMatch {
    let mut out = HistoryMatch::default();
    let mut hits: Vec<Hit> = Vec::new();

    for e in &hist.ring {
        if e.key == n.key {
            out.exact_seqs.push(e.seq);
        }
        // Substring matching requires >= 6 meaningful chars OR weight >= 8.0 (e.g. 4 kanji).
        // Shorter 4..=5 kana phrases (そうだね / ありがとう) only match whole segments so they
        // never false-positive when embedded inside a brand-new long monologue.
        if e.meaningful >= 6 || e.weight >= 8.0 {
            for (pos, _) in n.key.match_indices(e.key.as_str()) {
                hits.push(Hit {
                    start: pos,
                    end: pos + e.key.len(),
                    seq: e.seq,
                    meaningful: e.meaningful,
                });
                if hits.len() >= MAX_HITS_CAP {
                    break;
                }
            }
        } else if e.meaningful >= 4 {
            for i in 0..n.seg_count() {
                let r = n.seg_range(i);
                if &n.key[r.clone()] == e.key.as_str() {
                    hits.push(Hit {
                        start: r.start,
                        end: r.end,
                        seq: e.seq,
                        meaningful: e.meaningful,
                    });
                    if hits.len() >= MAX_HITS_CAP {
                        break;
                    }
                }
            }
        }
        if hits.len() >= MAX_HITS_CAP {
            break;
        }
    }

    if hits.is_empty() {
        return out;
    }

    // Drop hits strictly nested inside a longer hit.
    let all = hits.clone();
    hits.retain(|h| {
        !all.iter().any(|g| {
            g.start <= h.start && h.end <= g.end && (g.end - g.start) > (h.end - h.start)
        })
    });
    hits.sort_by_key(|h| (h.start, h.end, h.seq));

    // Deduplicate identical byte ranges (keeping the most recent seq) so one repeated line
    // in history never inflates match_count M from 1 to 2.
    let mut dedup_hits: Vec<Hit> = Vec::with_capacity(hits.len());
    for h in hits {
        if let Some(last) = dedup_hits.last_mut() {
            if last.start == h.start && last.end == h.end {
                if h.seq > last.seq {
                    *last = h;
                }
                continue;
            }
        }
        dedup_hits.push(h);
    }

    out.match_count = dedup_hits.len();
    out.long_match_count = dedup_hits.iter().filter(|h| h.meaningful >= 10).count();
    out.max_hit_seq = dedup_hits.iter().map(|h| h.seq).max();

    // Range-union coverage over `n.key`.
    let mut covered = vec![false; n.key.len()];
    for h in &dedup_hits {
        covered[h.start..h.end].fill(true);
    }

    let cnt = n.seg_count();
    let mut seg_cov_chars = vec![0usize; cnt];
    let mut seg_total_chars = vec![0usize; cnt];
    for i in 0..cnt {
        let r = n.seg_range(i);
        for (off, ch) in n.key[r.clone()].char_indices() {
            if char_weight(ch) > 0.0 {
                seg_total_chars[i] += 1;
                if covered[r.start + off] {
                    seg_cov_chars[i] += 1;
                }
            }
        }
    }

    // Exclude standalone speaker-name lines (e.g. `桜小路ルナ\n「……そうね」`) from denominator
    // when computing dump coverage R, regardless of kanji weight.
    let mut covered_total = 0usize;
    let mut effective_total = 0usize;
    for i in 0..cnt {
        let r = n.seg_range(i);
        let seg_str = &n.key[r];
        let is_known_name = names.contains(seg_str) || n.names.iter().any(|x| x == seg_str);
        let next_is_covered_quote =
            i + 1 < cnt && n.seg_quoted[i + 1] && seg_cov_chars[i + 1] > 0;
        let is_standalone_speaker_label = out.match_count >= 2
            && !n.seg_quoted[i]
            && seg_cov_chars[i] == 0
            && seg_total_chars[i] <= 10
            && !seg_str.contains(['。', '！', '？'])
            && next_is_covered_quote;

        if is_known_name || is_standalone_speaker_label {
            continue;
        }
        covered_total += seg_cov_chars[i];
        effective_total += seg_total_chars[i];
    }

    out.coverage_ratio = if effective_total == 0 {
        if covered_total > 0 { 1.0 } else { 0.0 }
    } else {
        (covered_total as f32 / effective_total as f32).min(1.0)
    };

    // NVL cumulative page-append check:
    // If >= 2 segments, the final segment is completely novel (>= 4 meaningful chars),
    // and the preceding matched segments end right at `hist.tail()` in forward order,
    // this is an NVL page append (L1\nL2\nL3\nNewLine4) rather than a backlog dump.
    if cnt >= 2 {
        if let Some(tail_seq) = hist.tail() {
            let last_i = cnt - 1;
            let last_is_novel = seg_cov_chars[last_i] == 0 && seg_total_chars[last_i] >= 4;
            if last_is_novel {
                let last_seg_start = n.seg_starts[last_i];
                let prefix_hits: Vec<&Hit> =
                    dedup_hits.iter().filter(|h| h.end <= last_seg_start).collect();
                let starts_at_zero = prefix_hits.first().is_some_and(|h| h.start == 0);
                let hits_tail = prefix_hits.last().is_some_and(|h| h.seq == tail_seq);
                let forward_order = prefix_hits.windows(2).all(|w| w[0].seq < w[1].seq);
                if starts_at_zero && hits_tail && forward_order {
                    // Collect all trailing contiguous novel segments (usually just `last_i`).
                    let mut first_novel = last_i;
                    while first_novel > 0 && seg_cov_chars[first_novel - 1] == 0 {
                        first_novel -= 1;
                    }
                    // Every prefix segment before `first_novel` must be fully covered (no uncovered
                    // narration like `と呟いた。` remaining on the same line as a quoted sentence).
                    let prefix_fully_covered = (0..first_novel)
                        .all(|i| seg_cov_chars[i] == seg_total_chars[i] && seg_total_chars[i] > 0);
                    if prefix_fully_covered {
                        let novel_text = n.seg_orig[first_novel..cnt].join("\n");
                        if !novel_text.trim().is_empty() {
                            out.nvl_novel_tail = Some(novel_text);
                        }
                    }
                }
            }
        }
    }

    out
}

// ───────────────────────────── detector ─────────────────────────────

#[derive(Debug)]
enum Mode {
    Live,
    /// Brief 150ms hold used ONLY for older 6..=13 char exact repeats in Live mode
    /// (catches Kirikiri/BGI line-by-line bursts without blocking repeated phrases like 「おはようございます」).
    Pending {
        cand: Candidate,
        key: String,
        meaningful: usize,
        weight: f32,
        deadline: Instant,
    },
    /// Active fast-skip wave (pace-triggered, Ctrl-triggered, or SkipDump-triggered).
    /// Holds only the latest candidate as the landing line; suppresses superseded lines as `SkipBurst`.
    SkipWave {
        landing: Candidate,
        landing_key: String,
        landing_meaningful: usize,
        landing_weight: f32,
        deadline: Instant,
        burst_count: usize,
    },
    /// Actively scrolling/viewing backlog; suppresses any repeat until a novel line arrives or timeout expires.
    BacklogSession {
        last_at: Instant,
    },
}

#[derive(Debug)]
struct Emitted {
    key: String,
    at: Instant,
}

#[derive(Debug)]
pub struct BacklogDetector {
    cfg: Config,
    history: History,
    mode: Mode,
    names: HashSet<String>,
    primary_thread: Option<ThreadKey>,
    last_emitted: Option<Emitted>,
    last_novel_at: Option<Instant>,
    suppressed_ring: VecDeque<Candidate>,
}

impl Default for BacklogDetector {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl BacklogDetector {
    pub fn new(cfg: Config) -> Self {
        Self {
            history: History::new(cfg.history_cap),
            cfg,
            mode: Mode::Live,
            names: HashSet::new(),
            primary_thread: None,
            last_emitted: None,
            last_novel_at: None,
            suppressed_ring: VecDeque::new(),
        }
    }

    pub fn set_config(&mut self, enabled: bool, settle_window: Duration, flush_delay: Duration) {
        self.cfg.enabled = enabled;
        self.cfg.settle_window = settle_window;
        self.cfg.flush_delay = flush_delay;
    }

    pub fn set_flush_delay(&mut self, flush_delay: Duration) {
        self.cfg.flush_delay = flush_delay;
    }

    pub fn set_primary_thread(&mut self, t: Option<ThreadKey>) {
        if self.primary_thread != t {
            self.primary_thread = t;
            self.reset_transient();
        }
    }

    /// Clears transient state (`mode`, `last_emitted`, `last_novel_at`) without wiping
    /// loaded per-game history (used when switching threads within the same game).
    pub fn reset_transient(&mut self) {
        self.mode = Mode::Live;
        self.last_emitted = None;
        self.last_novel_at = None;
    }

    /// Full session reset (used when detaching or switching to a different game).
    pub fn reset_session(&mut self) {
        self.mode = Mode::Live;
        self.history.clear();
        self.names.clear();
        self.last_emitted = None;
        self.last_novel_at = None;
        self.suppressed_ring.clear();
    }

    /// Seeds history from raw dialogue strings (e.g. unit tests or unnormalized logs).
    pub fn seed_history<'a>(&mut self, lines: impl IntoIterator<Item = &'a str>) {
        for l in lines {
            let n = normalize(l);
            if !n.key.is_empty() {
                self.history.push(n.key, n.meaningful, n.weight);
            }
        }
    }

    /// Seeds history directly from pre-normalized keys persisted in `flood_history.json`.
    pub fn seed_history_keys<'a>(&mut self, keys: impl IntoIterator<Item = &'a str>) {
        for k in keys {
            if !k.is_empty() {
                let m = meaningful_len(k);
                let w = weight_of(k);
                self.history.push(k.to_string(), m, w);
            }
        }
    }

    /// Exports up to `max` most recent normalized keys for per-game persistence.
    pub fn export_history_keys(&self, max: usize) -> Vec<String> {
        self.history.export_keys(max)
    }

    /// Recovery hatch: take back the most recently suppressed line.
    pub fn take_last_suppressed(&mut self) -> Option<Candidate> {
        self.suppressed_ring.pop_back()
    }

    /// Gap threshold for entering `SkipWave` on Line 2 in `Live` mode.
    /// Capped at `200ms` so fast manual clicking is never misclassified even on high `flush_delay`.
    fn burst_entry_window(&self) -> Duration {
        (self.cfg.flush_delay + Duration::from_millis(60))
            .clamp(Duration::from_millis(100), Duration::from_millis(200))
    }

    /// Continuation / settle window once confirmed inside a `SkipWave` (`burst_count >= 3`,
    /// `ctrl_held`, or `SkipDump`). Uses `flush_delay` hysteresis so LunaHost jitter never
    /// prematurely splits an active skip wave.
    fn wave_settle_window(&self) -> Duration {
        let min_for_flush =
            self.cfg.flush_delay.min(Duration::from_millis(200)) + Duration::from_millis(80);
        self.cfg.settle_window.max(min_for_flush)
    }

    /// Releases expired `Pending` / `SkipWave` landing lines and ends idle `BacklogSession`s.
    pub fn on_tick(&mut self, now: Instant, ctrl_held: bool) -> Outcome {
        let mut out = Outcome::default();
        enum TickAction {
            None,
            FlushPending,
            EndBacklog,
            FlushSkipWave,
        }

        let ctrl_ceiling = (self.wave_settle_window() * 2).max(Duration::from_millis(350));
        let action = match &self.mode {
            Mode::Live => TickAction::None,
            Mode::Pending { deadline, .. } => {
                if now >= *deadline {
                    TickAction::FlushPending
                } else {
                    TickAction::None
                }
            }
            Mode::BacklogSession { last_at } => {
                if now.saturating_duration_since(*last_at) >= self.cfg.backlog_timeout {
                    TickAction::EndBacklog
                } else {
                    TickAction::None
                }
            }
            Mode::SkipWave {
                landing, deadline, ..
            } => {
                let quiet = now.saturating_duration_since(landing.at);
                if (!ctrl_held && now >= *deadline) || (ctrl_held && quiet >= ctrl_ceiling) {
                    TickAction::FlushSkipWave
                } else {
                    TickAction::None
                }
            }
        };

        match action {
            TickAction::None => {}
            TickAction::FlushPending => self.flush_pending(&mut out),
            TickAction::EndBacklog => self.mode = Mode::Live,
            TickAction::FlushSkipWave => self.flush_skip_wave(&mut out),
        }

        out
    }

    pub fn on_line(&mut self, c: Candidate, ctrl_held: bool) -> Outcome {
        let now = c.at;
        let mut out = self.on_tick(now, ctrl_held);

        let n = normalize(&c.text);
        if n.key.is_empty() {
            out.suppressed.push((c, Reason::Empty));
            return out;
        }

        if !self.cfg.enabled {
            self.flush_pending(&mut out);
            self.flush_skip_wave(&mut out);
            self.mode = Mode::Live;
            self.accept_emitted(&n.key, n.meaningful, n.weight, now);
            out.emit.push(c);
            return out;
        }

        // Remember explicit speaker names (capped at 256 so set never grows unboundedly).
        if self.names.len() < 256 {
            for name in &n.names {
                if self.names.len() < 256 {
                    self.names.insert(name.clone());
                }
            }
        }

        // ── Stage 1: Immediate Redraw ────────────────────────────────────────
        if self.is_redraw(&n.key, now) {
            if let Mode::BacklogSession { last_at } = &mut self.mode {
                *last_at = now;
            }
            self.suppress(&mut out, c, Reason::Redraw);
            return out;
        }

        // ── Stage 2 & 3: Order-Independent History Analysis ──────────────────
        let hm = analyze_history(&n, &self.history, &self.names);

        // NVL cumulative page-append safeguard: if the engine re-emitted the previous page
        // plus a brand-new trailing line, extract ONLY the novel trailing line and continue.
        if let Some(novel_tail) = hm.nvl_novel_tail {
            let tail_norm = normalize(&novel_tail);
            let tail_cand = Candidate::new(novel_tail, c.thread, now);
            self.handle_live_or_skip(tail_cand, tail_norm, ctrl_held, now, &mut out);
            return out;
        }

        // Stage 2: Multi-line backlog dump (order-independent, runs BEFORE any novelty veto).
        let is_dump = (hm.match_count >= self.cfg.dump_high_matches
            && (hm.coverage_ratio >= self.cfg.dump_high_min_coverage || hm.long_match_count >= 3))
            || (hm.match_count >= self.cfg.dump_min_matches
                && hm.coverage_ratio >= self.cfg.dump_min_coverage);

        if is_dump {
            self.discard_held_for_backlog(&mut out, Reason::BacklogDump);
            self.mode = Mode::BacklogSession { last_at: now };
            self.suppress(&mut out, c, Reason::BacklogDump);
            return out;
        }

        // Stage 3: Single-line history replay.
        let single_replay =
            !hm.exact_seqs.is_empty() || (hm.match_count == 1 && hm.coverage_ratio >= 0.95);
        let in_backlog = matches!(self.mode, Mode::BacklogSession { .. });
        let in_skip_wave = matches!(self.mode, Mode::SkipWave { .. });
        let in_pending = matches!(self.mode, Mode::Pending { .. });

        if in_backlog && (single_replay || (hm.match_count >= 1 && hm.coverage_ratio >= 0.50)) {
            self.mode = Mode::BacklogSession { last_at: now };
            self.suppress(&mut out, c, Reason::BacklogScroll);
            return out;
        }

        if single_replay {
            let nearest_seq = hm.exact_seqs.last().copied().or(hm.max_hit_seq);
            let is_recent = self.history.tail().is_some_and(|t| {
                nearest_seq.is_some_and(|s| t.saturating_sub(s) <= self.cfg.replay_recent_lines)
            });

            // Skipping into already-read text: suppress as BacklogRun without breaking skip state.
            if in_skip_wave || ctrl_held {
                let settle = self.wave_settle_window();
                if let Mode::SkipWave {
                    deadline,
                    burst_count,
                    ..
                } = &mut self.mode
                {
                    *deadline = now + settle;
                    *burst_count += 1;
                }
                self.suppress(&mut out, c, Reason::BacklogRun);
                return out;
            }

            // Second repeat within Pending window -> confirmed Kirikiri/BGI line-by-line burst!
            if in_pending {
                self.discard_held_for_backlog(&mut out, Reason::BacklogScroll);
                self.mode = Mode::BacklogSession { last_at: now };
                self.suppress(&mut out, c, Reason::BacklogScroll);
                return out;
            }

            // Immediate suppress: full unique sentence (>= 14 chars) OR recent 1..=4 lines (>= 6 chars).
            if n.meaningful >= self.cfg.replay_immediate_min_chars
                || (is_recent && n.meaningful >= self.cfg.replay_recent_min_chars)
            {
                self.mode = Mode::BacklogSession { last_at: now };
                self.suppress(&mut out, c, Reason::BacklogScroll);
                return out;
            }

            // Older 6..=13 char exact repeat in Live mode (e.g. 「おはようございます」):
            // hold briefly for 150ms so scroll bursts suppress it with 0 leaks, while standalone
            // repeated phrases emit cleanly!
            if n.meaningful >= self.cfg.replay_recent_min_chars {
                self.mode = Mode::Pending {
                    cand: c,
                    key: n.key,
                    meaningful: n.meaningful,
                    weight: n.weight,
                    deadline: now + self.cfg.pending_hold_window,
                };
                out.held = true;
                return out;
            }
            // <= 5 meaningful chars (「え？」「ああ」「はい」) in Live mode fall through and emit!
        }

        // ── Stage 4 & 5: Novel / Live or Skip Wave ──────────────────────────
        self.handle_live_or_skip(c, n, ctrl_held, now, &mut out);
        out
    }

    fn handle_live_or_skip(
        &mut self,
        c: Candidate,
        n: Normalized,
        ctrl_held: bool,
        now: Instant,
        out: &mut Outcome,
    ) {
        // Any prior Pending repeat (e.g. legit 「おはようございます」) emits in order before novel text.
        if matches!(self.mode, Mode::Pending { .. }) {
            self.flush_pending(out);
        }
        // Novel text exits BacklogSession immediately.
        if matches!(self.mode, Mode::BacklogSession { .. }) {
            self.mode = Mode::Live;
        }

        let in_skip_wave = matches!(self.mode, Mode::SkipWave { .. });
        let in_active_skip = ctrl_held || in_skip_wave;

        // Stage 4: Structural multi-turn concatenated dump splitter (uses pre-speaker-strip `c.raw`).
        let split_source = if !c.raw.is_empty() { &c.raw } else { &c.text };
        if let Some((prefix_dump, last_turn)) = split_multiturn_skip_dump(split_source, in_active_skip)
        {
            self.last_novel_at = Some(now);
            let prev_count = match std::mem::replace(&mut self.mode, Mode::Live) {
                Mode::SkipWave {
                    landing,
                    burst_count,
                    ..
                } => {
                    self.suppress(out, landing, Reason::SkipBurst);
                    burst_count
                }
                _ => 0,
            };

            self.suppress(
                out,
                Candidate::new(prefix_dump, c.thread, now),
                Reason::SkipDump,
            );

            let last_norm = normalize(&last_turn);
            let settle = self.wave_settle_window();
            self.mode = Mode::SkipWave {
                landing: Candidate::new(last_turn, c.thread, now),
                landing_key: last_norm.key,
                landing_meaningful: last_norm.meaningful,
                landing_weight: last_norm.weight,
                deadline: now + settle,
                burst_count: prev_count.saturating_add(2).max(3),
            };
            out.held = true;
            return;
        }

        // Stage 5: Pace + Ctrl SkipWave state machine.
        let prev_novel_at = self.last_novel_at.replace(now);

        // Case 5A: Already in SkipWave -> suppress prior held line and hold new landing line.
        if let Mode::SkipWave {
            landing,
            burst_count,
            ..
        } = std::mem::replace(&mut self.mode, Mode::Live)
        {
            self.suppress(out, landing, Reason::SkipBurst);
            let settle = self.wave_settle_window();
            self.mode = Mode::SkipWave {
                landing: c,
                landing_key: n.key,
                landing_meaningful: n.meaningful,
                landing_weight: n.weight,
                deadline: now + settle,
                burst_count: burst_count.saturating_add(1),
            };
            out.held = true;
            return;
        }

        // Case 5B: Physical Ctrl held in game window -> hold even Line 1 so 0 lines leak on Ctrl-skip.
        if ctrl_held {
            let settle = self.wave_settle_window();
            self.mode = Mode::SkipWave {
                landing: c,
                landing_key: n.key,
                landing_meaningful: n.meaningful,
                landing_weight: n.weight,
                deadline: now + settle,
                burst_count: 1,
            };
            out.held = true;
            return;
        }

        // Case 5C: Line 2 arriving within burst_entry of Line 1 -> hold briefly (emits if user stops).
        let burst_entry = self.burst_entry_window();
        if prev_novel_at.is_some_and(|prev| now.saturating_duration_since(prev) < burst_entry) {
            self.mode = Mode::SkipWave {
                landing: c,
                landing_key: n.key,
                landing_meaningful: n.meaningful,
                landing_weight: n.weight,
                deadline: now + self.cfg.settle_window,
                burst_count: 2,
            };
            out.held = true;
            return;
        }

        // Case 5D: Normal live reading -> accept into history and emit at 0ms!
        self.accept_emitted(&n.key, n.meaningful, n.weight, now);
        out.emit.push(c);
    }

    fn is_redraw(&self, key: &str, now: Instant) -> bool {
        match &self.mode {
            Mode::Pending { key: k, .. } if k == key => return true,
            Mode::SkipWave { landing_key, .. } if landing_key == key => return true,
            _ => {}
        }
        let Some(e) = self.last_emitted.as_ref() else {
            return false;
        };
        let recent = now.saturating_duration_since(e.at) < self.cfg.redraw_window;
        e.key == key && (recent || matches!(self.mode, Mode::BacklogSession { .. }))
    }

    fn discard_held_for_backlog(&mut self, out: &mut Outcome, reason: Reason) {
        match std::mem::replace(&mut self.mode, Mode::Live) {
            Mode::Pending { cand, .. } => self.suppress(out, cand, reason),
            Mode::SkipWave { landing, .. } => self.suppress(out, landing, Reason::SkipBurst),
            Mode::Live | Mode::BacklogSession { .. } => {}
        }
    }

    fn flush_pending(&mut self, out: &mut Outcome) {
        if let Mode::Pending {
            cand,
            key,
            meaningful,
            weight,
            ..
        } = std::mem::replace(&mut self.mode, Mode::Live)
        {
            self.accept_emitted(&key, meaningful, weight, cand.at);
            out.emit.push(cand);
        }
    }

    fn flush_skip_wave(&mut self, out: &mut Outcome) {
        if let Mode::SkipWave {
            landing,
            landing_key,
            landing_meaningful,
            landing_weight,
            ..
        } = std::mem::replace(&mut self.mode, Mode::Live)
        {
            self.accept_emitted(&landing_key, landing_meaningful, landing_weight, landing.at);
            out.emit.push(landing);
        }
    }

    /// Clean-history invariant: ONLY actually emitted lines are recorded into `history` and `last_emitted`.
    fn accept_emitted(&mut self, key: &str, meaningful: usize, weight: f32, at: Instant) {
        if !key.is_empty() {
            self.history.push(key.to_string(), meaningful, weight);
            self.last_emitted = Some(Emitted {
                key: key.to_string(),
                at,
            });
        }
    }

    fn suppress(&mut self, out: &mut Outcome, c: Candidate, reason: Reason) {
        if self.suppressed_ring.len() == self.cfg.suppressed_ring_cap {
            self.suppressed_ring.pop_front();
        }
        self.suppressed_ring.push_back(c.clone());
        out.suppressed.push((c, reason));
    }
}

// ───────────────────────────── tests ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: ThreadKey = ThreadKey(1);

    const STORY: [&str; 25] = [
        "「今日はいい天気だね、散歩でもしようか」",
        "「うん、駅前の公園まで歩いてみよう」",
        "二人は並んで坂道をゆっくりと下っていった。",
        "「そういえば、昨日の宿題はもう終わった？」",
        "「まだ半分しか終わってないんだよね」",
        "風が吹いて、桜の花びらが舞い上がった。",
        "「見て、あそこに猫がいるよ」",
        "「本当だ、白くてふわふわしてるね」",
        "猫はこちらを一瞥すると、塀の向こうへ消えた。",
        "「逃げられちゃったね」",
        "「お腹が空いたから、何か食べに行こう」",
        "「駅前に新しいパン屋ができたらしいよ」",
        "店の前にはすでに長い行列ができていた。",
        "「すごい人だね、少し待つことになりそう」",
        "「せっかく来たんだし、並んでみようよ」",
        "列はゆっくりと進み、やがて店の中に入れた。",
        "「どれも美味しそうで迷っちゃうな」",
        "「私はこのクロワッサンにしようかな」",
        "焼きたての香りが店内いっぱいに広がっている。",
        "「じゃあ僕はメロンパンにするよ」",
        "会計を済ませて、二人は店の外に出た。",
        "「公園のベンチで食べようか」",
        "「いいね、ちょうど日陰になってるし」",
        "遠くで子供たちの笑い声が聞こえる。",
        "「こういう休日も悪くないね」",
    ];

    struct Sim {
        det: BacklogDetector,
        t0: Instant,
    }

    impl Sim {
        fn new() -> Self {
            Self::with(Config::default())
        }
        fn with(cfg: Config) -> Self {
            Self {
                det: BacklogDetector::new(cfg),
                t0: Instant::now(),
            }
        }
        fn at(&self, ms: u64) -> Instant {
            self.t0 + Duration::from_millis(ms)
        }
        fn line(&mut self, ms: u64, text: &str) -> Outcome {
            self.det.on_line(Candidate::new(text, MAIN, self.at(ms)), false)
        }
        fn line_ctrl(&mut self, ms: u64, text: &str) -> Outcome {
            self.det.on_line(Candidate::new(text, MAIN, self.at(ms)), true)
        }
        fn line_raw(&mut self, ms: u64, raw: &str, cleaned: &str) -> Outcome {
            self.det
                .on_line(Candidate::with_raw(raw, cleaned, MAIN, self.at(ms)), false)
        }
        fn tick(&mut self, ms: u64) -> Outcome {
            self.det.on_tick(self.at(ms), false)
        }
        fn tick_ctrl(&mut self, ms: u64) -> Outcome {
            self.det.on_tick(self.at(ms), true)
        }
        fn read(&mut self, start_ms: u64, gap_ms: u64, lines: &[&str]) -> u64 {
            let mut t = start_ms;
            for (i, l) in lines.iter().enumerate() {
                t = start_ms + i as u64 * gap_ms;
                let o = self.line(t, l);
                assert_eq!(texts(&o.emit), vec![*l], "live line not emitted at 0ms: {l}");
                assert!(!o.held && o.suppressed.is_empty());
            }
            t
        }
    }

    fn texts(v: &[Candidate]) -> Vec<&str> {
        v.iter().map(|c| c.text.as_str()).collect()
    }
    fn reasons(o: &Outcome) -> Vec<Reason> {
        o.suppressed.iter().map(|(_, r)| *r).collect()
    }

    // ── False-Negative Prevention Tests (MUST SUPPRESS) ──

    #[test]
    fn fn1_four_kanji_speaker_name_backlog_dump_is_suppressed() {
        let mut s = Sim::new();
        let l1 = "「……そうね、それが一番いいと思うわ」";
        let l2 = "「わかりました、すぐにお支度いたします」";
        let t = s.read(0, 2000, &[l1, l2]);

        // Inline 4-kanji speaker names (weight 8..9 > old label_max_weight 6.0)
        let dump_inline = format!("桜小路ルナ{}小倉朝日{}", l1, l2);
        let o = s.line(t + 1000, &dump_inline);
        assert!(o.emit.is_empty() && !o.held, "inline 4-kanji dump leaked!");
        assert_eq!(reasons(&o), vec![Reason::BacklogDump]);

        // Separate-line 4-kanji speaker names
        let dump_lines = format!("桜小路ルナ\n{}\n小倉朝日\n{}", l1, l2);
        let o2 = s.line(t + 5000, &dump_lines);
        assert!(o2.emit.is_empty() && !o2.held, "separate-line 4-kanji dump leaked!");
        assert_eq!(reasons(&o2), vec![Reason::BacklogDump]);
    }

    #[test]
    fn fn2_partial_presession_backlog_dump_is_suppressed() {
        let mut s = Sim::new();
        let t = s.read(0, 2000, &STORY[..5]);
        // 1 UI header + 1 pre-session line + 3 known history lines -> M=3, R>=0.35
        let dump = format!(
            "バックログ\n「これは起動前に読んでいた古い台詞だよ」\n{}\n{}\n{}",
            STORY[2], STORY[3], STORY[4]
        );
        let o = s.line(t + 1000, &dump);
        assert!(o.emit.is_empty() && !o.held, "partial pre-session dump leaked!");
        assert_eq!(reasons(&o), vec![Reason::BacklogDump]);
    }

    #[test]
    fn fn3_non_contiguous_out_of_order_backlog_dump_is_suppressed() {
        let mut s = Sim::new();
        let t = s.read(0, 2000, &STORY[..10]);
        let dump = format!("{}\n{}\n{}", STORY[8], STORY[5], STORY[2]);
        let o = s.line(t + 1000, &dump);
        assert!(o.emit.is_empty() && !o.held);
        assert_eq!(reasons(&o), vec![Reason::BacklogDump]);
    }

    #[test]
    fn fn4_single_slow_wheel_up_replay_zero_leak() {
        let mut s = Sim::new();
        let t = s.read(0, 2000, &STORY[..10]);
        // Full sentence (>= 14 chars) scrolled up slowly 10 seconds later -> immediate suppress!
        let o1 = s.line(t + 10_000, STORY[1]);
        assert!(o1.emit.is_empty() && !o1.held);
        assert_eq!(reasons(&o1), vec![Reason::BacklogScroll]);

        // Recent 1..=4 line even if 6..=13 chars -> immediate suppress!
        let mut s2 = Sim::new();
        let t2 = s2.read(0, 2000, &[STORY[0], "「わかりました」", STORY[1]]);
        let o2 = s2.line(t2 + 8000, "「わかりました」");
        assert!(o2.emit.is_empty() && !o2.held);
        assert_eq!(reasons(&o2), vec![Reason::BacklogScroll]);
    }

    #[test]
    fn fn5_kirikiri_line_by_line_burst_of_short_phrases_zero_leak() {
        let mut s = Sim::new();
        let mut script: Vec<&str> = vec!["「おはようございます」", "「わかりました」"];
        script.extend_from_slice(&STORY[..10]);
        let t = s.read(0, 2000, &script);
        // Burst of 2 older 6..=13 char phrases spaced 5ms apart -> 0 leaks!
        let o1 = s.line(t + 5000, "「わかりました」");
        assert!(o1.emit.is_empty() && o1.held);
        let o2 = s.line(t + 5005, "「おはようございます」");
        assert!(o2.emit.is_empty() && !o2.held);
        assert_eq!(o2.suppressed.len(), 2);
        assert!(s.tick(t + 5500).emit.is_empty());
    }

    #[test]
    fn fn6_jittery_flush_delay_skip_wave_never_leaks_mid_wave() {
        // User's exact config: flush_delay=50ms, settle_window=80ms.
        // Previously any >80ms jitter broke the wave and leaked intermediate lines!
        let mut s = Sim::with(Config {
            flush_delay: Duration::from_millis(50),
            settle_window: Duration::from_millis(80),
            ..Config::default()
        });
        let t = s.read(0, 2000, &STORY[..5]);
        let base = t + 2000;

        // Line 1 emits at 0ms; Line 2 at +70ms (< burst_entry 110ms) enters SkipWave;
        // Lines 3..7 arrive with irregular 75..115ms jitter (all < wave_settle 130ms!).
        let o1 = s.line(base, STORY[5]);
        assert_eq!(texts(&o1.emit), vec![STORY[5]]);

        let offsets = [70u64, 145, 255, 360, 470];
        let mut mid_emits = 0;
        for (k, &off) in offsets.iter().enumerate() {
            let o = s.line(base + off, STORY[6 + k]);
            mid_emits += o.emit.len();
            assert!(o.held, "line {} at +{}ms should stay held in SkipWave", k, off);
        }
        assert_eq!(mid_emits, 0, "jittery flush_delay skip wave leaked intermediate lines!");

        // Once quiet for wave_settle (130ms), ONLY final landing line emits!
        let o_land = s.tick(base + 470 + 140);
        assert_eq!(texts(&o_land.emit), vec![STORY[10]]);
    }

    #[test]
    fn fn7_ctrl_held_suppresses_even_line_1_and_keeps_history_clean() {
        let mut s = Sim::new();
        let t = s.read(0, 2000, &STORY[..5]);
        let base = t + 2000;

        // Hold Ctrl and skip through STORY[5..12]
        for (k, &line) in STORY[5..12].iter().enumerate() {
            let o = s.line_ctrl(base + k as u64 * 60, line);
            assert!(o.emit.is_empty() && o.held, "Ctrl-held line {k} should not emit");
        }
        // Release Ctrl -> after settle, ONLY STORY[11] emits!
        let o_land = s.tick(base + 6 * 60 + 150);
        assert_eq!(texts(&o_land.emit), vec![STORY[11]]);

        // Clean-history invariant: skipped STORY[6] must NOT be in history!
        // If user reloads save and reads STORY[6] normally, it emits at 0ms.
        let o_reread = s.line(base + 5000, STORY[6]);
        assert_eq!(texts(&o_reread.emit), vec![STORY[6]]);
        assert!(o_reread.suppressed.is_empty());

        // Ctrl quiet ceiling: if game stops at a choice while Ctrl stays held for 400ms, landing emits!
        let o_choice = s.line_ctrl(base + 8000, STORY[15]);
        assert!(o_choice.emit.is_empty() && o_choice.held);
        let o_ceil = s.tick_ctrl(base + 8400);
        assert_eq!(texts(&o_ceil.emit), vec![STORY[15]]);
    }

    #[test]
    fn fn8_mixed_read_unread_skip_wave_no_boundary_leak() {
        let mut s = Sim::new();
        let t = s.read(0, 2000, &STORY[..6]);
        let base = t + 2000;
        // Start Ctrl-skip: 2 read lines -> 3 unread lines -> 1 read line -> landing unread line
        let seq = [STORY[2], STORY[3], STORY[6], STORY[7], STORY[4], STORY[8]];
        let mut emitted = 0;
        for (k, &l) in seq.iter().enumerate() {
            let o = s.line_ctrl(base + k as u64 * 50, l);
            emitted += o.emit.len();
        }
        assert_eq!(emitted, 0);
        let o_land = s.tick(base + 5 * 50 + 200);
        assert_eq!(texts(&o_land.emit), vec![STORY[8]]);
    }

    #[test]
    fn fn9_persisted_history_keys_block_backlog_after_restart() {
        let mut s1 = Sim::new();
        s1.read(0, 2000, &STORY[..6]);
        let exported = s1.det.export_history_keys(100);

        // Simulate Kiroku restart with persisted history seeded
        let mut s2 = Sim::new();
        s2.det.seed_history_keys(exported.iter().map(|k| k.as_str()));
        let dump = STORY[1..5].join("\n");
        let o = s2.line(1000, &dump);
        assert!(o.emit.is_empty());
        assert_eq!(reasons(&o), vec![Reason::BacklogDump]);
    }

    // ── False-Positive Prevention Tests (MUST EMIT REAL DIALOGUE) ──

    #[test]
    fn fp1_common_medium_phrase_repeated_later_in_live_play_is_emitted() {
        let mut s = Sim::new();
        let mut script: Vec<&str> = vec!["「おはようございます」", "「わかりました」"];
        script.extend_from_slice(&STORY[..10]);
        let t = s.read(0, 2000, &script);

        // 40 seconds later, character legitimately says 「おはようございます」 again
        let o = s.line(t + 40_000, "「おはようございます」");
        assert!(o.held && o.suppressed.is_empty());
        let o_tick = s.tick(t + 40_200);
        assert_eq!(texts(&o_tick.emit), vec!["「おはようございます」"]);
        assert!(o_tick.suppressed.is_empty());
    }

    #[test]
    fn fp2_incidental_short_past_lines_inside_new_monologue_emit_at_0ms() {
        let mut s = Sim::new();
        let t = s.read(0, 2000, &["「そうだね」", "「ありがとう」", "「大丈夫だよ」"]);
        let mono = "「そうだね、本当にありがとう。君がいてくれればきっと大丈夫だよ、だからもう何も心配しないで前に進もう。」";
        let o = s.line(t + 3000, mono);
        assert_eq!(texts(&o.emit), vec![mono]);
        assert!(o.suppressed.is_empty() && !o.held);
    }

    #[test]
    fn fp3_quoted_flashbacks_emit_at_0ms() {
        let mut s = Sim::new();
        let t = s.read(0, 2000, &STORY[..8]);
        let one = format!("{}——あの時の言葉が、今も胸の奥に残っている。", STORY[1]);
        assert_eq!(texts(&s.line(t + 2000, &one).emit), vec![one.as_str()]);

        let mut s2 = Sim::new();
        let t2 = s2.read(0, 2000, &["「行くな」", STORY[0], "「待ってる」", STORY[1]]);
        let lit = "「行くな」「待ってる」——あの言葉が今も胸の奥に残っている。";
        assert_eq!(texts(&s2.line(t2 + 2000, lit).emit), vec![lit]);
    }

    #[test]
    fn fp4_nvl_cumulative_page_append_emits_new_trailing_line() {
        let mut s = Sim::new();
        let t = s.read(0, 2000, &STORY[..3]);
        // NVL game redraws STORY[0..3] plus brand new STORY[3]
        let nvl_page = format!("{}\n{}\n{}\n{}", STORY[0], STORY[1], STORY[2], STORY[3]);
        let o = s.line(t + 2000, &nvl_page);
        assert_eq!(texts(&o.emit), vec![STORY[3]]);
        assert!(o.suppressed.is_empty());
    }

    #[test]
    fn fp5_nvl_or_adv_single_click_multi_paragraph_narration_is_not_split() {
        let mut s = Sim::new();
        let nvl_click = "雨が降り出した。\n傘は持っていない。\n駅まではまだ遠い。\n仕方なく軒下に駆け込んだ。\n冷たい風が頬を撫でた。";
        let o = s.line(2000, nvl_click);
        assert_eq!(texts(&o.emit), vec![nvl_click]);
        assert!(o.suppressed.is_empty() && !o.held);
    }

    #[test]
    fn fp6_inline_quoted_words_in_single_sentence_are_not_split() {
        let mut s = Sim::new();
        let line = "「赤」「青」「黄」の三色が、夕焼けの空に溶け合っていた。";
        let o = s.line(2000, line);
        assert_eq!(texts(&o.emit), vec![line]);
        assert!(o.suppressed.is_empty() && !o.held);
    }

    #[test]
    fn fp7_long_monologue_over_300_chars_is_never_split_or_suppressed() {
        let mut s = Sim::new();
        let long_line = "「あの日の夕暮れ、駅のホームで君が言った言葉を今でも鮮明に覚えている。風が強く吹いていて、遠くの踏切の警報機が鳴り響く中で、僕たちは何も言えずにただ立ち尽くしていた。季節がいくつも巡って、街の景色がどれだけ変わってしまっても、あの瞬間の温度だけは決して消えることがないのだと、今になってようやく気がついたんだ。これからもずっと、忘れることはないだろう。」";
        let o = s.line(2000, long_line);
        assert_eq!(texts(&o.emit), vec![long_line]);
        assert!(o.suppressed.is_empty() && !o.held);
    }

    #[test]
    fn fp8_fast_manual_clicking_at_220ms_never_suppressed_even_with_high_flush_delay() {
        let mut s = Sim::with(Config {
            flush_delay: Duration::from_millis(250),
            settle_window: Duration::from_millis(120),
            ..Config::default()
        });
        // Even with flush_delay=250ms, burst_entry is capped at 200ms so 220ms manual clicks all emit at 0ms!
        s.read(1000, 220, &STORY[..5]);
    }

    #[test]
    fn fp9_quick_two_line_double_tap_emits_both() {
        let mut s = Sim::new();
        let o1 = s.line(1000, STORY[0]);
        assert_eq!(texts(&o1.emit), vec![STORY[0]]);
        let o2 = s.line(1070, STORY[1]);
        assert!(o2.emit.is_empty() && o2.held && o2.suppressed.is_empty());
        let o_tick = s.tick(1220);
        assert_eq!(texts(&o_tick.emit), vec![STORY[1]]);
    }

    #[test]
    fn fp10_session_reset_prevents_cross_game_held_leak() {
        let mut s = Sim::new();
        let o = s.line_ctrl(1000, STORY[0]);
        assert!(o.held);
        s.det.reset_session();
        assert!(s.tick(2000).emit.is_empty(), "held line from previous game leaked!");
    }

    #[test]
    fn fp11_multiturn_skip_dump_uses_raw_speaker_tags_before_cleaning() {
        let mut s = Sim::new();
        let raw = "柊一郎「お嬢様なのに、趣味はおじさんなのか」妙花「おじさんってぇのは心外だが……まぁそうだな」組長「さて、そろそろ本題に入ろうか」";
        // Simulate cleaner stripping the first speaker tag only
        let cleaned = "「お嬢様なのに、趣味はおじさんなのか」妙花「おじさんってぇのは心外だが……まぁそうだな」組長「さて、そろそろ本題に入ろうか」";
        let o = s.line_raw(1000, raw, cleaned);
        assert!(o.emit.is_empty() && o.held);
        assert_eq!(reasons(&o), vec![Reason::SkipDump]);
        let o_land = s.tick(1200);
        assert_eq!(texts(&o_land.emit), vec!["組長「さて、そろそろ本題に入ろうか」"]);
    }

    #[test]
    fn fn10_colon_formatted_backlog_without_brackets_is_suppressed() {
        let mut s = Sim::new();
        let t = s.read(0, 2000, &STORY[..5]);
        // Backlog drops 「」 and formats speaker with fullwidth colon `ルナ：` or ASCII `Luna: `
        let replay_fw = "ルナ：今日はいい天気だね、散歩でもしようか";
        let o1 = s.line(t + 5000, replay_fw);
        assert!(o1.emit.is_empty() && !o1.held);
        assert_eq!(reasons(&o1), vec![Reason::BacklogScroll]);

        let replay_ascii = "Luna: うん、駅前の公園まで歩いてみよう";
        let o2 = s.line(t + 5500, replay_ascii);
        assert!(o2.emit.is_empty() && !o2.held);
        assert_eq!(reasons(&o2), vec![Reason::BacklogScroll]);
    }

    #[test]
    fn fp12_pending_repeat_followed_by_fast_live_line_flushes_both_in_order() {
        let mut s = Sim::new();
        let mut script: Vec<&str> = vec!["「わかりました」"];
        script.extend_from_slice(&STORY[..8]);
        let t = s.read(0, 2000, &script);

        // Older 6..=13 char repeat enters Pending; brand-new live line arrives 100ms later
        let o1 = s.line(t + 10_000, "「わかりました」");
        assert!(o1.held && o1.emit.is_empty() && o1.suppressed.is_empty());

        let o2 = s.line(t + 10_100, STORY[8]);
        assert_eq!(texts(&o2.emit), vec!["「わかりました」", STORY[8]]);
        assert!(o2.suppressed.is_empty());
    }

    #[test]
    fn fp13_nvl_m1_line2_append_extracts_tail_while_mid_sentence_quote_stays_intact() {
        // M = 1 NVL append: L1 -> L1\nL2 emits only L2
        let mut s = Sim::new();
        let t = s.read(0, 2000, &[STORY[0]]);
        let page2 = format!("{}\n{}", STORY[0], STORY[1]);
        let o = s.line(t + 2000, &page2);
        assert_eq!(texts(&o.emit), vec![STORY[1]]);
        assert!(o.suppressed.is_empty());

        // Mid-paragraph quote of previous line (does NOT start at byte 0) stays completely intact
        let mid_quote = format!("彼女は急に{}と呟いた。\nそして静かに立ち上がった。", STORY[1]);
        let o2 = s.line(t + 4000, &mid_quote);
        assert_eq!(texts(&o2.emit), vec![mid_quote.as_str()]);
        assert!(o2.suppressed.is_empty());
    }
}
