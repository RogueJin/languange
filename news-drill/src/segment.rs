use crate::bilibili;
use crate::config::Config;
use crate::omlx::Omlx;
use crate::transcribe;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;

const MAX_TRANSCRIPT_CHARS: usize = 40_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Topic {
    pub title: String,
    pub summary: String,
    pub start: f64,
    pub end: f64,
    pub keywords: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
}

pub fn load(cfg: &Config, bvid: &str) -> Result<Vec<Topic>> {
    let path = cfg.video_dir(bvid).join("topics.json");
    let text = fs::read_to_string(&path).with_context(|| {
        format!(
            "reading {} — run `news-drill segment` first",
            path.display()
        )
    })?;
    Ok(serde_json::from_str(&text)?)
}

pub fn run(cfg: &Config, bvid: &str, n_topics: usize, force: bool) -> Result<()> {
    let dir = cfg.video_dir(bvid);
    let out = dir.join("topics.json");
    if out.exists() && !force {
        println!("already segmented: {}", out.display());
        return Ok(());
    }
    let transcript = transcribe::load(cfg, bvid)?;
    let meta = bilibili::load_meta(cfg, bvid)?;
    let duration = transcript
        .last()
        .map(|s| s.end)
        .unwrap_or(meta.duration as f64)
        .max(meta.duration as f64);

    let mut text = String::new();
    for s in &transcript {
        let line = format!("[{:.1}] {}\n", s.start, s.text);
        if text.len() + line.len() > MAX_TRANSCRIPT_CHARS {
            text.push_str("[... transcript truncated ...]\n");
            break;
        }
        text.push_str(&line);
    }

    let count_hint = if n_topics > 0 {
        format!("exactly {n_topics}")
    } else {
        "as many as the content naturally has, typically 3 to 6".to_string()
    };
    let system = "You segment English news transcripts into topics. You output only valid JSON.";
    let user = format!(
        "Here is a timestamped transcript of an English news video (each line is [start_seconds] text).\n\n{text}\n\
        Split it into {count_hint} topics. For each topic output:\n\
        - title: short English title\n\
        - summary: 2-3 sentence English summary\n\
        - start: start time in seconds (number, use a timestamp from the transcript)\n\
        - end: end time in seconds (number)\n\
        - keywords: 5-8 important words or short phrases that appear in this topic\n\
        - questions: 1-2 open discussion questions in English that a learner can answer aloud about this topic (e.g. causes, impacts, opinions)\n\n\
        Rules:\n\
        - If the video opens with a brief headlines preview of the day's stories (e.g. \"top stories today ...\" or a quick rundown before the main reports), make that brief its own first topic titled \"Headlines Brief\". Each full story then gets its own topic.\n\
        - Topics must be in time order; together they must cover 0 to {duration:.0} seconds; boundaries must use transcript timestamps.\n\
        - Output ONLY a JSON array, no markdown fences, no commentary."
    );

    let omlx = Omlx::new(cfg)?;
    omlx.check()?;
    println!("segmenting transcript with {} ...", cfg.omlx_model);

    let mut last_err = anyhow!("no attempt made");
    for attempt in 0..2 {
        let prompt = if attempt == 0 {
            user.clone()
        } else {
            format!("{user}\n\nIMPORTANT: output ONLY the raw JSON array, nothing else.")
        };
        let resp = omlx.chat(system, &prompt)?;
        match parse_topics(&resp).and_then(|t| validate(t, duration)) {
            Ok(topics) => {
                fs::write(&out, serde_json::to_string_pretty(&topics)?)?;
                println!("{} topics saved to {}", topics.len(), out.display());
                for (i, t) in topics.iter().enumerate() {
                    println!(
                        "  {}. {} ({:.0}s - {:.0}s)",
                        i + 1,
                        t.title,
                        t.start,
                        t.end
                    );
                }
                return Ok(());
            }
            Err(e) => {
                eprintln!("segmentation attempt {} failed: {e:#}", attempt + 1);
                last_err = e;
            }
        }
    }
    Err(last_err.context("segmentation failed after 2 attempts"))
}

/// A clean sentence: (start_seconds, end_seconds, text). Ends are aligned to
/// whisper segment boundaries, so audio cut on [start, end] matches the text.
pub type TimedSent = (f64, f64, String);

/// Load or generate sentences.json: clean, complete sentences (8-30 words)
/// re-segmented from whisper breath groups by the LLM, for shadowing/dictation.
/// The LLM only provides the text and a rough start hint; exact start/end are
/// then word-aligned back onto the whisper segments (its timestamps are too
/// unreliable to cut audio by). Falls back to punctuation merging when the LLM
/// is unavailable.
pub fn sentences(cfg: &Config, bvid: &str) -> Result<Vec<TimedSent>> {
    let path = cfg.video_dir(bvid).join("sentences.json");
    if path.exists() {
        // Old caches without end times fail to parse and are regenerated.
        if let Ok(v) = serde_json::from_str::<Vec<TimedSent>>(&fs::read_to_string(&path)?) {
            return Ok(v);
        }
    }
    let transcript = transcribe::load(cfg, bvid)?;
    match llm_sentences(cfg, &transcript) {
        Ok(raw) => {
            let sents = align_to_transcript(&transcript, &raw);
            fs::write(&path, serde_json::to_string_pretty(&sents)?)?;
            println!("sentences.json: {} clean sentences", sents.len());
            Ok(sents)
        }
        Err(e) => {
            eprintln!("LLM sentence split failed ({e:#}), using punctuation merge");
            let refs: Vec<&transcribe::Segment> = transcript.iter().collect();
            Ok(crate::practice::merge_sentences(&refs))
        }
    }
}

#[derive(serde::Deserialize)]
struct LlmSentence {
    start: f64,
    text: String,
}

fn llm_sentences(cfg: &Config, transcript: &[transcribe::Segment]) -> Result<Vec<(f64, String)>> {
    let omlx = Omlx::new(cfg)?;
    // /no_think keeps the reasoning budget for actual JSON output.
    let system = "You re-segment transcripts into natural sentences for language learners. Output only valid JSON. /no_think";
    let whole = llm_sentences_chunk(&omlx, system, transcript);
    match whole {
        Ok(s) => Ok(s),
        Err(e) => {
            eprintln!("whole-transcript split failed ({e:#}); retrying in halves");
            let mid = transcript.len() / 2;
            let mut out = llm_sentences_chunk(&omlx, system, &transcript[..mid])?;
            out.extend(llm_sentences_chunk(&omlx, system, &transcript[mid..])?);
            Ok(out)
        }
    }
}

fn llm_sentences_chunk(
    omlx: &Omlx,
    system: &str,
    transcript: &[transcribe::Segment],
) -> Result<Vec<(f64, String)>> {
    let mut text = String::new();
    for s in transcript {
        let line = format!("[{:.1}] {}\n", s.start, s.text);
        if text.len() + line.len() > MAX_TRANSCRIPT_CHARS {
            break;
        }
        text.push_str(&line);
    }
    let user = format!(
        "Here is a timestamped transcript produced by a speech recognizer (breath groups, unreliable punctuation).\n\n{text}\n\
        Re-segment it into natural, complete sentences suitable for read-aloud shadowing practice:\n\
        - each sentence 8-30 words, ending at a real sentence or clause boundary, NEVER mid-phrase\n\
        - preserve the original words and order; you may only adjust punctuation\n\
        - start = the start time of the transcript line where the sentence begins (number)\n\
        - cover the entire text with no gaps and no overlaps\n\
        Output ONLY a JSON array like [{{\"start\": 0.0, \"text\": \"...\"}}]."
    );
    let resp = omlx.chat(system, &user)?;
    let start = resp.find('[').ok_or_else(|| anyhow!("no JSON array"))?;
    let end = resp.rfind(']').ok_or_else(|| anyhow!("no JSON array"))?;
    let mut sents: Vec<LlmSentence> = serde_json::from_str(&resp[start..=end])?;
    sents.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap());
    let duration = transcript.last().map(|s| s.end).unwrap_or(0.0);
    let mut out = Vec::new();
    for s in sents {
        let words = s.text.split_whitespace().count();
        if s.start >= 0.0 && s.start <= duration && (3..=60).contains(&words) {
            let clean = s.text.trim().to_string();
            if !clean.is_empty() && (out.last() as Option<&(f64, String)>).map(|p: &(f64, String)| p.1 != clean).unwrap_or(true) {
                out.push((s.start, clean));
            }
        }
    }
    if out.len() < 3 {
        return Err(anyhow!("too few sentences from LLM"));
    }
    Ok(out)
}

/// Word-align LLM sentences onto the whisper transcript: each sentence's
/// start/end become the start of the first / end of the last whisper segment
/// its words were found in.
///
/// For every sentence we try each occurrence of its first content word as an
/// anchor and greedily match the remaining words forward/backward (window 12,
/// tolerant of LLM rewording). The anchor with the most hits wins (ties:
/// closest to the LLM's start hint). A sentence is accepted only when ≥60%
/// of its words matched; otherwise it falls back to `end == start`, letting
/// the caller estimate the end from the next sentence's start. Sentences are
/// independent — one bad match cannot derail the rest — with a mild
/// monotonicity constraint (each match must start at/after the previous
/// sentence's first matched word).
pub fn align_to_transcript(
    transcript: &[transcribe::Segment],
    sents: &[(f64, String)],
) -> Vec<TimedSent> {
    fn norm(w: &str) -> String {
        w.chars()
            .filter(|c| c.is_alphanumeric() || *c == '\'')
            .collect::<String>()
            .to_lowercase()
    }
    const STOP: &[&str] = &[
        "that", "this", "there", "their", "they", "them", "then", "than", "when", "what", "with",
        "from", "have", "has", "been", "were", "your", "about", "would", "could", "should",
        "these", "those", "which", "where", "well",
    ];
    // Flat word stream: (normalized word, transcript segment index).
    let mut words: Vec<(String, usize)> = Vec::new();
    for (i, s) in transcript.iter().enumerate() {
        for w in s.text.split_whitespace() {
            let n = norm(w);
            if !n.is_empty() {
                words.push((n, i));
            }
        }
    }
    // Word index where each transcript segment starts (for hint → position).
    let mut seg_word_start: Vec<usize> = Vec::with_capacity(transcript.len());
    {
        let mut acc = 0;
        for i in 0..transcript.len() {
            if i > 0 {
                acc += transcript[i - 1]
                    .text
                    .split_whitespace()
                    .filter(|w| !norm(w).is_empty())
                    .count();
            }
            seg_word_start.push(acc);
        }
    }
    let hint_pos = |hint: f64| -> usize {
        // First segment starting at/after hint-2s → its first word index.
        match transcript
            .iter()
            .position(|s| s.start >= hint - 2.0)
        {
            Some(i) => seg_word_start[i],
            None => words.len(),
        }
    };

    // Greedy match around anchor `a` (index of sw[anchor_idx] in `words`).
    // Returns (hits, first_word_idx, last_word_idx).
    let greedy = |sw: &[String], a: usize, anchor_idx: usize| -> (usize, usize, usize) {
        let mut hits = 1;
        let mut first = a;
        // Backward for words before the anchor.
        let mut q = a as i64 - 1;
        for w in sw[..anchor_idx].iter().rev() {
            let mut found = None;
            let mut j = q;
            while j >= 0 && j > q - 12 {
                if words[j as usize].0 == *w {
                    found = Some(j);
                    break;
                }
                j -= 1;
            }
            if let Some(j) = found {
                first = j as usize;
                q = j - 1;
                hits += 1;
            }
        }
        // Forward for words after the anchor.
        let mut last = a;
        let mut q = a + 1;
        let mut misses = 0;
        for w in &sw[anchor_idx + 1..] {
            let limit = (q + 12).min(words.len());
            let mut found = None;
            let mut j = q;
            while j < limit {
                if words[j].0 == *w {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            match found {
                Some(j) => {
                    last = j;
                    q = j + 1;
                    hits += 1;
                    misses = 0;
                }
                None => {
                    misses += 1;
                    if misses > 6 {
                        break;
                    }
                }
            }
        }
        (hits, first, last)
    };

    let mut out: Vec<TimedSent> = Vec::with_capacity(sents.len());
    let mut prev_word = 0usize;
    for (hint, text) in sents {
        let sw: Vec<String> = text
            .split_whitespace()
            .map(norm)
            .filter(|s| !s.is_empty())
            .collect();
        if sw.is_empty() || words.is_empty() {
            out.push((*hint, *hint, text.clone()));
            continue;
        }
        // Anchor: first content word (>=4 chars, not a stopword).
        let anchor_idx = sw
            .iter()
            .position(|w| w.len() >= 4 && !STOP.contains(&w.as_str()))
            .unwrap_or(0);
        let anchor = &sw[anchor_idx];
        let hp = hint_pos(*hint);
        let mut best: Option<(usize, usize, usize)> = None; // (hits, first, last)
        for (a, w) in words.iter().enumerate().skip(prev_word) {
            if w.0 != *anchor {
                continue;
            }
            let (hits, first, last) = greedy(&sw, a, anchor_idx);
            let better = match &best {
                None => true,
                Some((bh, bf, _)) => {
                    hits > *bh || (hits == *bh && first.abs_diff(hp) < bf.abs_diff(hp))
                }
            };
            if better {
                best = Some((hits, first, last));
            }
            // Perfect score can't be beaten; only a closer tie could.
            if hits == sw.len() && first.abs_diff(hp) <= 12 {
                break;
            }
        }
        match best {
            Some((hits, first, last))
                if hits >= 4 && hits * 5 >= sw.len() * 3 =>
            {
                prev_word = first;
                out.push((
                    transcript[words[first].1].start,
                    transcript[words[last].1].end,
                    text.clone(),
                ));
            }
            // No reliable alignment: end == start signals "estimate from
            // the next sentence's start".
            _ => out.push((*hint, *hint, text.clone())),
        }
    }
    out
}

/// Extract and parse the JSON array from a model response that may contain
/// markdown fences or surrounding commentary.
pub fn parse_topics(resp: &str) -> Result<Vec<Topic>> {
    let start = resp
        .find('[')
        .ok_or_else(|| anyhow!("no JSON array found in response"))?;
    let end = resp
        .rfind(']')
        .ok_or_else(|| anyhow!("no closing bracket found"))?;
    if end <= start {
        return Err(anyhow!("malformed JSON array in response"));
    }
    let topics: Vec<Topic> = serde_json::from_str(&resp[start..=end])?;
    Ok(topics)
}

/// Sort topics by start time, clamp into [0, duration], and resolve overlaps
/// by splitting at the midpoint.
fn validate(mut topics: Vec<Topic>, duration: f64) -> Result<Vec<Topic>> {
    if topics.is_empty() {
        return Err(anyhow!("model returned zero topics"));
    }
    topics.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap());
    for t in &mut topics {
        t.start = t.start.clamp(0.0, duration);
        t.end = t.end.clamp(0.0, duration);
    }
    for i in 1..topics.len() {
        if topics[i].start < topics[i - 1].end {
            let mid = (topics[i].start + topics[i - 1].end) / 2.0;
            topics[i - 1].end = mid;
            topics[i].start = mid;
        }
        if topics[i].end <= topics[i].start {
            topics[i].end = duration;
        }
    }
    if topics[0].end <= topics[0].start {
        return Err(anyhow!("first topic has an empty time range"));
    }
    Ok(topics)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fenced_json() {
        let resp = "Here you go:\n```json\n[{\"title\":\"A\",\"summary\":\"s\",\"start\":0.0,\"end\":10.0,\"keywords\":[\"x\"]}]\n```\nDone.";
        let topics = parse_topics(resp).unwrap();
        assert_eq!(topics.len(), 1);
        assert_eq!(topics[0].title, "A");
    }

    #[test]
    fn validate_sorts_and_splits_overlaps() {
        let topics = vec![
            Topic {
                title: "B".into(),
                summary: String::new(),
                start: 20.0,
                end: 30.0,
                keywords: vec![],
                questions: vec![],
            },
            Topic {
                title: "A".into(),
                summary: String::new(),
                start: 0.0,
                end: 25.0,
                keywords: vec![],
                questions: vec![],
            },
        ];
        let topics = validate(topics, 30.0).unwrap();
        assert_eq!(topics[0].title, "A");
        assert_eq!(topics[0].end, 22.5);
        assert_eq!(topics[1].start, 22.5);
    }

    #[test]
    fn validate_rejects_empty() {
        assert!(validate(vec![], 30.0).is_err());
    }

    #[test]
    fn align_maps_sentences_to_segment_bounds() {
        let tr = vec![
            crate::transcribe::Segment { start: 0.0, end: 2.0, text: "First the president arrived".into(), avg_logprob: None },
            crate::transcribe::Segment { start: 2.0, end: 4.5, text: "in Montreal for the summit.".into(), avg_logprob: None },
            crate::transcribe::Segment { start: 4.6, end: 6.0, text: "Well the EU extended".into(), avg_logprob: None },
            crate::transcribe::Segment { start: 6.0, end: 8.0, text: "an offer of membership.".into(), avg_logprob: None },
        ];
        // LLM output: reworded punctuation, second start hint too early.
        let sents = vec![
            (0.0, "First, the president arrived in Montreal for the summit.".to_string()),
            (5.0, "Well, the EU extended an offer of membership.".to_string()),
        ];
        let out = align_to_transcript(&tr, &sents);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].0, out[0].1), (0.0, 4.5));
        assert_eq!((out[1].0, out[1].1), (4.6, 8.0));
    }

    #[test]
    fn align_falls_back_when_unmatched() {
        let tr = vec![crate::transcribe::Segment {
            start: 0.0,
            end: 1.0,
            text: "hello world.".into(),
            avg_logprob: None,
        }];
        let sents = vec![(0.0, "completely different words here.".to_string())];
        let out = align_to_transcript(&tr, &sents);
        // end == start signals the caller to estimate from the next sentence.
        assert_eq!(out[0].0, out[0].1);
    }
}
