use crate::bilibili;
use crate::config::{Config, PracticeConfig};
use crate::cut::{self, slugify};
use crate::enrich::{self, TopicEnrich};
use crate::segment::{self, Topic};
use crate::transcribe::{self, Segment};
use anyhow::{Context, Result};
use chrono::{Duration, NaiveDate};
use std::fs;
use std::path::Path;

const REVIEW_INTERVALS_DAYS: [i64; 6] = [1, 2, 4, 7, 15, 30];

pub fn run(cfg: &Config, bvid: &str, _force: bool) -> Result<()> {
    let meta = bilibili::load_meta(cfg, bvid)?;
    let topics = segment::load(cfg, bvid)?;
    let transcript = transcribe::load(cfg, bvid)?;
    let enriches = enrich::load_or_generate(cfg, bvid, &topics, &transcript);

    // Reuse the existing practice dir for this video (whatever its date) so
    // re-runs never create duplicates; only brand-new videos get today's date.
    let dir_name = fs::read_dir(&cfg.practice_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.ends_with(&format!("-{bvid}")))
        .unwrap_or_else(|| {
            format!(
                "{}-{}",
                chrono::Local::now().date_naive().format("%Y-%m-%d"),
                bvid
            )
        });
    let out_dir = cfg.practice_dir.join(&dir_name);
    // The dir's own date is the learning date (keeps the review schedule
    // stable when regenerating an old practice).
    let today = chrono::NaiveDate::parse_from_str(dir_name.get(..10).unwrap_or(""), "%Y-%m-%d")
        .unwrap_or_else(|_| chrono::Local::now().date_naive());
    // Refresh topic clips (sent/chunks audio is timestamp-stable and kept).
    let clips_out = out_dir.join("clips");
    fs::create_dir_all(&clips_out)?;
    for entry in fs::read_dir(&clips_out)? {
        let path = entry?.path();
        if path.is_file() {
            fs::remove_file(&path).ok();
        }
    }

    // One self-contained directory per video: clips + matching subtitles + full subtitles.
    let clips_src = cfg.video_dir(bvid).join("clips");
    for (i, t) in topics.iter().enumerate() {
        let name = format!("{:02}-{}", i + 1, slugify(&t.title));
        for ext in ["mp3", "srt"] {
            let src = clips_src.join(format!("{name}.{ext}"));
            if src.exists() {
                fs::copy(&src, clips_out.join(format!("{name}.{ext}")))?;
            }
        }
    }
    fs::write(
        out_dir.join("full.srt"),
        transcribe::to_srt(&transcript, 0.0),
    )?;
    // Full audio for the "play the whole news" button.
    if let Ok(audio) = transcribe::audio_path(cfg, bvid) {
        fs::copy(&audio, out_dir.join("full.m4a")).ok();
    }

    let material = format!("news-practice/{dir_name}");
    let all_sentences = segment::sentences(cfg, bvid).unwrap_or_else(|_| {
        let refs: Vec<&Segment> = transcript.iter().collect();
        merge_sentences(&refs)
    });

    // Per-topic sentences with estimated end times (next sentence start).
    let topic_sents: Vec<Vec<Sent>> = topics
        .iter()
        .map(|t| sentences_in_range(&all_sentences, t.start, t.end))
        .collect();

    // Sentence + chunk audio so every shadowing sentence has its own original
    // sound. Skips files that already exist (regeneration stays fast).
    cut_sentence_audio(cfg, bvid, &topics, &topic_sents, &clips_out)?;

    let items = build_items(&topics, &transcript, &topic_sents, &enriches, &cfg.practice);
    let md = render_markdown(&meta, &topics, &topic_sents, &enriches, bvid, today, &cfg.practice);
    let practice_path = out_dir.join("practice.md");
    fs::write(&practice_path, &md)?;
    let html = render_html(&meta, &topics, &topic_sents, &enriches, bvid, today, &material, &cfg.practice);
    fs::write(out_dir.join("practice.html"), &html)?;
    fs::write(
        out_dir.join("drill.html"),
        crate::drill::drill_html(&material, &meta.title),
    )?;
    fs::write(
        out_dir.join("items.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "material": material,
            "bvid": bvid,
            "title": meta.title,
            "items": items,
        }))?,
    )?;
    println!("practice written: {}", practice_path.display());

    update_review_schedule(cfg, &dir_name, &meta.title, today)?;
    println!(
        "review schedule updated: {}",
        cfg.review_schedule().display()
    );
    Ok(())
}

/// A clean sentence with estimated start/end seconds.
#[derive(Debug, Clone)]
pub struct Sent {
    pub start: f64,
    pub end: f64,
    pub text: String,
    /// Index within the topic's sentence list (used for audio file names).
    pub idx: usize,
}

/// Sentences overlapping [start, end). Each sentence carries its own aligned
/// end time; when it is missing (alignment fallback), the end is estimated as
/// the next sentence's start. Ends are clamped to `range_end`.
fn sentences_in_range(all: &[(f64, f64, String)], start: f64, range_end: f64) -> Vec<Sent> {
    let mut out = Vec::new();
    for (k, (ts, te, text)) in all.iter().enumerate() {
        if *ts < start - 0.5 || *ts >= range_end {
            continue;
        }
        let mut end = *te;
        if end <= ts + 0.3 {
            end = all
                .get(k + 1)
                .map(|(n, _, _)| (*n).min(range_end))
                .unwrap_or(range_end);
        }
        let end = end.min(range_end);
        out.push(Sent {
            start: *ts,
            end: end.max(*ts + 0.5),
            text: text.clone(),
            idx: out.len(),
        });
    }
    out
}

/// Group a topic's sentences into practice chunks (Parts): a new chunk starts
/// after 4 sentences or ~45s. Capped at `max_chunks` by enlarging groups.
#[derive(Debug, Clone)]
pub struct Chunk {
    pub start: f64,
    pub end: f64,
    pub sents: Vec<Sent>,
}

pub fn make_chunks(sents: &[Sent], max_chunks: usize) -> Vec<Chunk> {
    let group = |size: usize| -> Vec<Chunk> {
        sents.chunks(size.max(1))
            .map(|g| Chunk {
                start: g[0].start,
                end: g[g.len() - 1].end,
                sents: g.to_vec(),
            })
            .collect()
    };
    // First pass: by time/sentence count.
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut cur: Vec<Sent> = Vec::new();
    for s in sents {
        let full = cur.len() >= 4
            || (!cur.is_empty() && s.end - cur[0].start > 45.0);
        if full {
            chunks.push(Chunk {
                start: cur[0].start,
                end: cur[cur.len() - 1].end,
                sents: std::mem::take(&mut cur),
            });
        }
        cur.push(s.clone());
    }
    if !cur.is_empty() {
        chunks.push(Chunk {
            start: cur[0].start,
            end: cur[cur.len() - 1].end,
            sents: cur,
        });
    }
    if chunks.len() > max_chunks {
        let size = sents.len().div_ceil(max_chunks);
        return group(size);
    }
    chunks
}

/// Pick the best `n` shadowing sentences of a chunk: keyword-rich and of
/// comfortable read-aloud length (10-25 words ideal). Returned in
/// chronological order. Deterministic — HTML and items.json must agree.
pub fn select_shadow<'a>(c: &'a Chunk, kw: &[String], n: usize) -> Vec<&'a Sent> {
    let kwl: Vec<String> = kw.iter().map(|k| k.to_lowercase()).collect();
    let mut scored: Vec<(usize, &Sent, i64)> = c
        .sents
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let lower = s.text.to_lowercase();
            let hits = kwl.iter().filter(|k| lower.contains(k.as_str())).count() as i64;
            let w = s.text.split_whitespace().count() as i64;
            let len_score = if (10..=25).contains(&w) {
                2
            } else if (6..=35).contains(&w) {
                1
            } else {
                0
            };
            (i, s, hits * 2 + len_score)
        })
        .collect();
    scored.sort_by_key(|&(_, _, sc)| std::cmp::Reverse(sc));
    let mut picked: Vec<(usize, &Sent)> = scored
        .into_iter()
        .take(n)
        .map(|(i, s, _)| (i, s))
        .collect();
    picked.sort_by_key(|&(i, _)| i);
    picked.into_iter().map(|(_, s)| s).collect()
}

/// Cut one mp3 per sentence (clips/sent/) and per chunk (clips/chunks/).
fn cut_sentence_audio(
    cfg: &Config,
    bvid: &str,
    topics: &[Topic],
    topic_sents: &[Vec<Sent>],
    clips_out: &Path,
) -> Result<()> {
    let audio = transcribe::audio_path(cfg, bvid)?;
    let sent_dir = clips_out.join("sent");
    let chunk_dir = clips_out.join("chunks");
    fs::create_dir_all(&sent_dir)?;
    fs::create_dir_all(&chunk_dir)?;
    let duration = transcribe::load(cfg, bvid)?
        .last()
        .map(|s| s.end)
        .unwrap_or(0.0);
    let mut jobs: Vec<(f64, f64, std::path::PathBuf)> = Vec::new();
    for (i, sents) in topic_sents.iter().enumerate() {
        let tn = i + 1;
        let _ = &topics[i];
        for (k, s) in sents.iter().enumerate() {
            jobs.push((
                s.start - 0.12,
                s.end + 0.15,
                sent_dir.join(format!("t{tn}-{k:02}.mp3")),
            ));
        }
        for (ci, c) in make_chunks(sents, cfg.practice.max_chunks).iter().enumerate() {
            jobs.push((
                c.start - 0.12,
                c.end + 0.15,
                chunk_dir.join(format!("t{tn}-c{ci}.mp3")),
            ));
        }
    }
    let total = jobs.len();
    for (n, (start, end, out)) in jobs.into_iter().enumerate() {
        if out.exists() {
            continue;
        }
        let start = start.max(0.0);
        let end = end.min(duration + 0.15);
        if end <= start + 0.05 {
            eprintln!(
                "warning: skipping bad cut range [{start:.2}, {end:.2}] for {}",
                out.display()
            );
            continue;
        }
        cut::ffmpeg(&[
            "-y".into(),
            "-loglevel".into(),
            "error".into(),
            "-ss".into(),
            format!("{:.3}", start).into(),
            "-to".into(),
            format!("{:.3}", end).into(),
            "-i".into(),
            audio.clone().into_os_string(),
            "-vn".into(),
            "-c:a".into(),
            "libmp3lame".into(),
            "-q:a".into(),
            "4".into(),
            out.clone().into_os_string(),
        ])?;
        if n % 50 == 0 {
            println!("sentence audio {n}/{total}");
        }
    }
    Ok(())
}

/// Most frequent content words (>=5 letters, not stopwords) in original case.
pub fn chunk_keywords(text: &str, n: usize) -> Vec<String> {
    const STOP: &[&str] = &[
        "about", "after", "again", "against", "because", "before", "being", "between", "could",
        "would", "should", "there", "their", "these", "those", "which", "while", "where", "whose",
        "under", "until", "through", "though", "during", "without", "within", "among", "along",
        "above", "below", "since", "other", "others", "still", "never", "every", "first", "second",
        "third", "much", "many", "more", "most", "some", "such", "only", "very", "just", "also",
        "into", "over", "from", "with", "that", "this", "they", "them", "then", "than", "when",
        "what", "have", "has", "had", "been", "were", "was", "are", "and", "but", "for", "not",
        "you", "your", "yours", "our", "ours", "its", "it's", "he", "she", "his", "her", "him",
        "said", "says", "going", "really", "right", "well", "now", "here", "out", "off", "one",
        "two", "three", "get", "got", "like", "know", "think", "mean", "yes", "yeah", "okay",
        "come", "came", "take", "took", "make", "made", "see", "seen", "way", "thing", "things",
    ];
    let mut counts: Vec<(String, String, usize)> = Vec::new(); // (lower, display, count)
    for w in text.split_whitespace() {
        let clean: String = w
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '\'')
            .to_string();
        if clean.chars().count() < 5 {
            continue;
        }
        let lower = clean.to_lowercase();
        if STOP.contains(&lower.as_str()) {
            continue;
        }
        match counts.iter_mut().find(|(l, _, _)| *l == lower) {
            Some((_, _, c)) => *c += 1,
            None => counts.push((lower, clean, 1)),
        }
    }
    counts.sort_by_key(|c| std::cmp::Reverse(c.2));
    counts.into_iter().take(n).map(|(_, d, _)| d).collect()
}

// ---------- items ----------

/// Interactive dictation entry: a sentence with blanks plus its own audio.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Dictation {
    pub audio: String,
    /// Sentence text with each target word replaced by `_____`.
    pub text: String,
    /// The blanked-out words, in order.
    pub answers: Vec<String>,
}

/// One scorable exercise item. Ids are stable: t{topic}-...[-{idx}].
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Item {
    pub id: String,
    pub topic: usize,
    pub topic_title: String,
    pub exercise: String,
    pub prompt: String,
    pub tts_text: String,
    pub reference: String,
    pub keywords: Vec<String>,
    /// Topic audio clip path relative to the material dir (for drill playback).
    #[serde(default)]
    pub clip: String,
    /// Per-item original audio (sentence/chunk), if any.
    #[serde(default)]
    pub audio: String,
    /// How many recorded attempts the UI offers (shadowing: 3).
    #[serde(default)]
    pub attempts: u8,
    /// Target language the learner should try to use (retell).
    #[serde(default)]
    pub targets: Vec<String>,
    /// Duration of the reference audio in seconds (pace scoring).
    #[serde(default)]
    pub ref_duration: f64,
    /// Discussion rounds (2 = initial question + one follow-up).
    #[serde(default)]
    pub rounds: u8,
    /// Interactive dictation entries.
    #[serde(default)]
    pub dictation: Vec<Dictation>,
}

fn base_item(
    tn: usize,
    t: &Topic,
    clip: &str,
    id_suffix: &str,
    exercise: &str,
) -> Item {
    Item {
        id: format!("t{tn}-{id_suffix}"),
        topic: tn,
        topic_title: t.title.clone(),
        exercise: exercise.into(),
        prompt: String::new(),
        tts_text: String::new(),
        reference: String::new(),
        keywords: vec![],
        clip: clip.into(),
        audio: String::new(),
        attempts: 0,
        targets: vec![],
        ref_duration: 0.0,
        rounds: 0,
        dictation: vec![],
    }
}

/// Build the exercise sequence for one video. Structure:
/// - Headlines Brief topic → gist exercises (order game + blind summary)
/// - Full-story topics → target language → per-chunk (bullets/shadowing/
///   dictation) → retell with target language → 2-round discussion
pub fn build_items(
    topics: &[Topic],
    transcript: &[Segment],
    topic_sents: &[Vec<Sent>],
    enriches: &[TopicEnrich],
    pc: &PracticeConfig,
) -> Vec<Item> {
    let mut items = Vec::new();
    for (i, t) in topics.iter().enumerate() {
        let tn = i + 1;
        let clip = format!("clips/{:02}-{}.mp3", tn, slugify(&t.title));
        let sents = &topic_sents[i];
        let enr = enriches.get(i).cloned().unwrap_or_default();
        let topic_ref = transcript
            .iter()
            .filter(|s| s.start >= t.start - 0.5 && s.start < t.end)
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");

        if enrich::is_brief(t) {
            // 总: gist-level work only — ordering + blind summary.
            let mut order = base_item(tn, t, &clip, "order", "order");
            order.prompt = sents
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            order.reference = order.prompt.clone();
            order.audio = clip.clone();
            items.push(order);

            let mut gist = base_item(tn, t, &clip, "gist", "gist");
            gist.prompt = "Without looking, sum up today's main stories in one or two sentences.".into();
            gist.tts_text =
                "Now, without looking, tell me today's main stories in one or two sentences."
                    .into();
            gist.reference = sents
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            gist.keywords = t.keywords.clone();
            gist.audio = clip.clone();
            items.push(gist);
            continue;
        }

        // 分: target language first (input), then chunked practice, then output.
        for (k, v) in enr.advanced.iter().take(pc.vocab_items).enumerate() {
            let mut it = base_item(tn, t, &clip, &format!("vocab-{k}"), "vocab");
            it.prompt = format!("**{}** ({}) {} — 例: {}", v.word, v.pos, v.zh, v.example);
            it.tts_text = format!(
                "Use the word {} in a sentence about this story.",
                v.word
            );
            it.reference = topic_ref.clone();
            it.keywords = vec![v.word.clone()];
            items.push(it);
        }

        for (ci, c) in make_chunks(sents, pc.max_chunks).iter().enumerate() {
            let chunk_text = c
                .sents
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let chunk_audio = format!("clips/chunks/t{tn}-c{ci}.mp3");
            let kw = chunk_keywords(&chunk_text, 6);

            let mut bullets = base_item(tn, t, &clip, &format!("c{ci}-bullets"), "bullets");
            bullets.prompt =
                "Listen to this part, then say the key points as bullet points (one sentence each).".into();
            bullets.tts_text =
                "Now tell me the key points of this part. Short bullet points, one sentence each."
                    .into();
            bullets.reference = chunk_text.clone();
            bullets.keywords = kw.clone();
            bullets.audio = chunk_audio.clone();
            items.push(bullets);

            // Shadowing only on the best sentences — repeating every single
            // sentence made a day's set unfinishable.
            for (k, s) in select_shadow(c, &kw, pc.shadow_per_chunk).iter().enumerate() {
                let mut it = base_item(
                    tn,
                    t,
                    &clip,
                    &format!("c{ci}-shadow-{k}"),
                    "shadowing",
                );
                it.prompt = s.text.clone();
                it.tts_text = "Repeat after the audio.".into();
                it.reference = s.text.clone();
                it.audio = format!("clips/sent/t{tn}-{:02}.mp3", s.idx);
                it.attempts = 3;
                it.ref_duration = s.end - s.start;
                items.push(it);
            }

            if let Some(d) = dictation_for_chunk(c, &kw, &format!("clips/sent/t{tn}-"), pc.dictation_per_chunk) {
                let mut it = base_item(tn, t, &clip, &format!("c{ci}-dictation"), "dictation");
                it.prompt = "Listen and fill in the missing words.".into();
                it.reference = d
                    .iter()
                    .map(|d| d.text.replace("_____", &format!("[{}]", d.answers.join("/"))))
                    .collect::<Vec<_>>()
                    .join("\n");
                it.dictation = d;
                items.push(it);
            }
        }

        let targets = enr.targets();
        let mut retell = base_item(tn, t, &clip, "retell", "retell");
        retell.prompt = t.summary.clone();
        retell.tts_text = "Now retell the whole story in your own words. Try to use the target language you just practiced.".into();
        retell.reference = topic_ref.clone();
        retell.keywords = if targets.is_empty() {
            t.keywords.clone()
        } else {
            targets.clone()
        };
        retell.targets = targets;
        retell.audio = clip.clone();
        items.push(retell);

        let question = if enr.question.is_empty() {
            t.questions.first().cloned().unwrap_or_default()
        } else {
            enr.question.clone()
        };
        if !question.is_empty() {
            let mut discuss = base_item(tn, t, &clip, "discuss", "discussion");
            discuss.prompt = question.clone();
            discuss.tts_text = question.clone();
            discuss.reference = topic_ref.clone();
            discuss.rounds = 2;
            discuss.audio = clip.clone();
            items.push(discuss);
        }
    }
    items
}

/// Blank out target words in a sentence. Targets: chunk keywords present in
/// the sentence plus long words (>=7 letters), up to 3 per sentence.
/// Returns (text with `_____`, answers) or None when nothing is blankable.
pub fn dictation_blank(sentence: &str, keywords: &[String]) -> Option<(String, Vec<String>)> {
    let words: Vec<&str> = sentence.split_whitespace().collect();
    let mut targets: Vec<(usize, String)> = Vec::new(); // (word index, display word)
    let kw_lower: Vec<String> = keywords.iter().map(|k| k.to_lowercase()).collect();
    for (idx, w) in words.iter().enumerate() {
        let clean = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '\'');
        if clean.chars().count() < 5 {
            continue;
        }
        let lower = clean.to_lowercase();
        let is_kw = kw_lower.iter().any(|k| k == &lower);
        let is_long = clean.chars().count() >= 7;
        if (is_kw || is_long) && !targets.iter().any(|(_, t)| t.to_lowercase() == lower) {
            targets.push((idx, clean.to_string()));
        }
    }
    // Prefer keyword hits, then longest words; keep left-to-right order.
    targets.sort_by(|a, b| {
        let a_kw = kw_lower.contains(&a.1.to_lowercase());
        let b_kw = kw_lower.contains(&b.1.to_lowercase());
        b_kw.cmp(&a_kw).then(b.1.len().cmp(&a.1.len()))
    });
    targets.truncate(3);
    targets.sort_by_key(|(i, _)| *i);
    if targets.is_empty() {
        return None;
    }
    let mut answers = Vec::new();
    let mut out_words: Vec<String> = words.iter().map(|w| w.to_string()).collect();
    for (idx, clean) in &targets {
        let w = &out_words[*idx];
        // Replace only the clean core, preserving surrounding punctuation.
        if let Some(pos) = w.find(clean.as_str()) {
            out_words[*idx] = format!("{}_____{}", &w[..pos], &w[pos + clean.len()..]);
            answers.push(clean.clone());
        }
    }
    if answers.is_empty() {
        return None;
    }
    Some((out_words.join(" "), answers))
}

/// Pick dictation sentences per chunk: keyword-rich, 8-30 words, up to `take`.
fn dictation_for_chunk(c: &Chunk, kw: &[String], sent_prefix: &str, take: usize) -> Option<Vec<Dictation>> {
    let mut scored: Vec<&Sent> = c
        .sents
        .iter()
        .filter(|s| {
            let w = s.text.split_whitespace().count();
            (8..=30).contains(&w)
        })
        .collect();
    scored.sort_by_key(|s| {
        std::cmp::Reverse(
            kw.iter()
                .filter(|k| s.text.to_lowercase().contains(&k.to_lowercase()))
                .count(),
        )
    });
    let mut out = Vec::new();
    for s in scored.into_iter().take(take) {
        if let Some((text, answers)) = dictation_blank(&s.text, kw) {
            out.push(Dictation {
                audio: format!("{sent_prefix}{:02}.mp3", s.idx),
                text,
                answers,
            });
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

// ---------- markdown ----------

fn render_markdown(
    meta: &bilibili::Meta,
    topics: &[Topic],
    topic_sents: &[Vec<Sent>],
    enriches: &[TopicEnrich],
    bvid: &str,
    today: NaiveDate,
    pc: &PracticeConfig,
) -> String {
    let mut md = format!(
        "# {} News Practice: {}\n\n- Source: [bilibili {}](https://www.bilibili.com/video/{})\n- Duration: {}:{:02}\n- Topics: {}\n\n---\n\n",
        today.format("%Y-%m-%d"),
        meta.title,
        bvid,
        bvid,
        meta.duration / 60,
        meta.duration % 60,
        topics.len()
    );

    for (i, t) in topics.iter().enumerate() {
        let tn = i + 1;
        let clip = format!("clips/{:02}-{}", tn, slugify(&t.title));
        let sents = &topic_sents[i];
        let enr = enriches.get(i).cloned().unwrap_or_default();

        if enrich::is_brief(t) {
            md += &format!(
                "## 📰 Headlines Brief: {}\n\n🎧 `{clip}.mp3`\n\n### 1. Gist 抓大意\n\n听完一遍简报（不要看原文）：\n\n1. 按顺序说出听到了哪几个新闻故事\n2. 用 1-2 句话总结整段简报\n\n<details><summary>原文（听完再看）</summary>\n\n",
                t.title
            );
            for s in sents {
                md += &format!("- [{}] {}\n", clip_ts(s.start - t.start), s.text);
            }
            md += "\n</details>\n\n---\n\n";
            continue;
        }

        md += &format!(
            "## Topic {tn}: {}\n\n🎧 `{clip}.mp3` ({:.0}s – {:.0}s)\n\n",
            t.title, t.start, t.end
        );

        // Target language
        md += "### 🎯 Target Language 目标语言\n\n先学这些表达，后面的输出练习里尽量用上：\n\n";
        if !enr.advanced.is_empty() {
            md += "**高级词汇**\n\n| 单词 | 词性 | 释义 | 例句 |\n|------|------|------|------|\n";
            for v in &enr.advanced {
                md += &format!("| {} | {} | {} | {} |\n", v.word, v.pos, v.zh, v.example);
            }
            md += "\n";
        }
        if !enr.phrases.is_empty() {
            md += "**Useful phrases**\n\n";
            for g in &enr.phrases {
                md += &format!("- {} — {}\n", g.text, g.zh);
            }
            md += "\n";
        }
        if !enr.transitions.is_empty() {
            md += "**Linking words**\n\n";
            for g in &enr.transitions {
                md += &format!("- {} — {}\n", g.text, g.zh);
            }
            md += "\n";
        }

        for (ci, c) in make_chunks(sents, pc.max_chunks).iter().enumerate() {
            md += &format!(
                "### Part {} ({:.0}s – {:.0}s)\n\n🎧 `clips/chunks/t{tn}-c{ci}.mp3`\n\n",
                ci + 1,
                c.start,
                c.end
            );
            md += "1. **Bullets**: listen, then say the key points (one sentence each)\n";
            md += "2. **Shadowing**: listen to each sentence, repeat with the same rhythm and intonation, 3 times\n\n";
            let kw = chunk_keywords(
                &c.sents
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
                6,
            );
            for s in select_shadow(c, &kw, pc.shadow_per_chunk) {
                md += &format!(
                    "   - [{}] {} 🎧 `clips/sent/t{tn}-{:02}.mp3`\n",
                    clip_ts(s.start - t.start),
                    s.text,
                    s.idx
                );
            }
            if let Some(ds) = dictation_for_chunk(c, &kw, &format!("clips/sent/t{tn}-"), pc.dictation_per_chunk) {
                md += "\n3. **Dictation**\n\n";
                for d in &ds {
                    md += &format!("   - {} （答案：{}）\n", d.text, d.answers.join(", "));
                }
            }
            md += "\n";
        }

        md += "### 🗣 Retell the Story\n\n";
        md += &format!("{}\n\n用你自己的话复述整个话题，尽量用上 Target Language：\n\n", t.summary);
        for tg in enr.targets() {
            md += &format!("- [ ] {tg}\n");
        }
        let question = if enr.question.is_empty() {
            t.questions.first().cloned().unwrap_or_default()
        } else {
            enr.question.clone()
        };
        if !question.is_empty() {
            md += &format!(
                "\n### 💬 Discussion (2 rounds)\n\nRound 1: {}\n\nRound 2: a follow-up generated from your answer.\n",
                question
            );
        }
        md += "\n---\n\n";
    }
    md
}

// ---------- html ----------

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Shared stylesheet with dark-mode variables (practice / drill / book / serve pages).
pub const APP_CSS: &str = ":root{--bg:#fff;--fg:#222;--muted:#888;--accent:#07c;--card:#f6f6f6;--border:#e6e6e6;--green:#3d9b4f}\
 @media (prefers-color-scheme:dark){:root{--bg:#14161a;--fg:#e8e8e8;--muted:#93a0ad;--accent:#5aa9ff;--card:#1e222b;--border:#2b313c;--green:#5cc46e}}\
 *{box-sizing:border-box}body{font-family:-apple-system,system-ui;max-width:640px;margin:0 auto;padding:16px;line-height:1.65;background:var(--bg);color:var(--fg)}\
 h1{font-size:1.25rem}h2{font-size:1.05rem;margin-top:2em}h3{font-size:.95rem;color:var(--accent);margin-bottom:.3em}\
 .meta{color:var(--muted);font-size:.85rem}a{color:var(--accent)}audio{width:100%;margin:.4em 0}\
 blockquote{border-left:3px solid var(--accent);margin:.5em 0;padding-left:.8em;color:var(--muted)}\
 details{background:var(--card);border-radius:8px;padding:.6em .8em;margin:.5em 0}summary{font-weight:600;color:var(--accent)}\
 ol,ul{padding-left:1.4em}li{margin:.3em 0}.ts{color:var(--muted);font-size:.8rem}label{display:block;margin:.25em 0}\
 audio{height:38px}\
 .audiorow{display:flex;align-items:center;gap:6px}\
 .audiorow audio{flex:1;min-width:0;margin:.2em 0}\
 .spd{flex:none;background:var(--card);border:1px solid var(--border);color:var(--fg);border-radius:6px;padding:.3em .45em;font-size:.78rem;min-width:3.2em}\
 .speedbar{display:flex;align-items:center;gap:6px;flex-wrap:wrap;margin:.5em 0;font-size:.85rem;color:var(--muted)}\
 .speedbar button{background:var(--card);border:1px solid var(--border);color:var(--fg);border-radius:6px;padding:.25em .6em}\
 .speedbar button.on{background:var(--accent);color:#fff;border-color:var(--accent)}\
 .chhead{display:flex;justify-content:space-between;align-items:baseline;gap:8px;flex-wrap:wrap}\
 .chhead h2{margin-bottom:.2em}\
 .item{border-top:1px solid var(--border);padding:.45em 0}.item.done{border-left:3px solid var(--green);padding-left:.6em}\
 .qtitle{margin:.2em 0}\
 .item.done .qtitle{color:var(--green)}\
 .item.done .qtitle::before{content:\"✅ \"}\
 .item.done .qtitle{cursor:pointer}\
 .item.done .qtitle::after{content:\"▾\";float:right;color:var(--muted);font-weight:400;font-size:.85em}\
 .item.done:not(.open) .qtitle::after{content:\"▸\"}\
 .item.done:not(.open)>*:not(.qtitle){display:none!important}\
 .controls{display:flex;align-items:center;gap:.8em;margin-top:.3em;flex-wrap:wrap}\
 .recbtn{font-size:.95rem;padding:.35em .9em;border-radius:8px;border:1px solid var(--accent);background:var(--accent);color:#fff;cursor:pointer}\
 .recbtn.recording{background:#d33;border-color:#d33}\
 .donebox{font-size:.75rem;color:var(--muted);opacity:.6}\
 .result{margin-top:.4em;font-size:.9rem;background:var(--card);border-radius:8px;padding:.5em .7em;display:none}\
 .result audio{height:30px;vertical-align:middle;max-width:60%}\
 .align{margin:.4em 0;line-height:1.8}\
 .align .sub{color:#e6a23c;border-bottom:2px wavy #e6a23c;cursor:help}\
 .align .miss{color:#d33;text-decoration:line-through}\
 .align .extra{color:var(--muted)}\
 .note{color:#e6a23c;margin:.3em 0}\
 .fb{margin-top:.4em;border-top:1px dashed var(--border);padding-top:.4em;white-space:pre-wrap}\
 button.ghost{display:inline-block;background:none;border:1px solid var(--border);color:var(--fg);border-radius:8px;padding:.35em .7em;cursor:pointer;text-decoration:none}\
 .item.playing{outline:2px solid var(--accent);border-radius:8px}\
 ruby{cursor:pointer}\
 ruby rt{visibility:hidden;font-size:.55em;color:var(--accent);font-weight:400;user-select:none}\
 body.furi-on ruby rt, ruby.show rt{visibility:visible}\
 .tabs{display:flex;gap:6px;overflow-x:auto;position:sticky;top:0;background:var(--bg);padding:.5em 0;z-index:5;scrollbar-width:none}\
 .tab{flex:none;padding:.3em .7em;border-radius:14px;border:1px solid var(--border);background:var(--card);color:var(--fg);font-size:.85rem;cursor:pointer}\
 .tab.on{background:var(--accent);color:#fff;border-color:var(--accent)}\
 .item.more{display:none}.item.more.show{display:block}\
 .morebtn{width:100%;margin:.6em 0;padding:.5em;background:var(--card);border:1px dashed var(--border);color:var(--muted);border-radius:8px;cursor:pointer}\
 .attempts{display:inline-flex;gap:4px}\
 .attempts span{border:1px solid var(--border);border-radius:6px;padding:.05em .45em;font-size:.75rem;color:var(--muted);min-width:1.6em;text-align:center}\
 .attempts span.hit{border-color:var(--green);color:var(--green);font-weight:600}\
 .dict{line-height:2.1;margin:.3em 0}\
 .dict input{border:1px solid var(--border);background:var(--bg);color:var(--fg);border-radius:6px;padding:.15em .35em;font-size:.9rem;width:7.5em;text-align:center}\
 .dict input.ok{border-color:var(--green);color:var(--green)}\
 .dict input.bad{border-color:#d33;color:#d33}\
 .dictmsg{font-size:.85rem;margin-left:.5em}\
 .chips{display:flex;flex-wrap:wrap;gap:6px;margin:.4em 0}\
 .chips span{background:var(--card);border:1px solid var(--border);border-radius:12px;padding:.15em .6em;font-size:.82rem}\
 .vtab{width:100%;border-collapse:collapse;font-size:.88rem;margin:.3em 0}\
 .vtab td,.vtab th{border-bottom:1px solid var(--border);padding:.3em .4em;text-align:left;vertical-align:top}\
 .vtab .zh{color:var(--muted)}\
 .ordbtn{display:block;width:100%;text-align:left;background:var(--card);border:1px solid var(--border);color:var(--fg);border-radius:8px;padding:.5em .7em;margin:.3em 0;cursor:pointer;font-size:.9rem}\
 .ordbtn.sel{opacity:.4}\
 .ordmsg{font-size:.85rem;color:var(--muted)}\
 .saybtn{background:none;border:none;cursor:pointer;font-size:.85rem;padding:0 .15em;vertical-align:middle}\
 .chips .say{cursor:pointer}.chips .say:hover{border-color:var(--accent)}\
 .step{font-size:.85rem;color:var(--accent);margin:.9em 0 .2em;font-weight:600}\
 #topnav{position:sticky;top:0;background:var(--bg);z-index:6;display:flex;gap:6px;overflow-x:auto;padding:.4em 0;scrollbar-width:none}\
 #topnav a{flex:none;font-size:.8rem;padding:.25em .65em;border-radius:12px;background:var(--card);border:1px solid var(--border);color:var(--fg);text-decoration:none}\
 #topnav a.cur{background:var(--accent);color:#fff;border-color:var(--accent)}\
 #sidenav{display:none}\
 @media (min-width:1250px){\
  #topnav{display:none}\
  #sidenav{display:block;position:fixed;right:14px;top:56px;width:222px;max-height:85vh;overflow:auto;font-size:.85rem;background:var(--bg);border:1px solid var(--border);border-radius:10px;padding:.5em;z-index:6}\
  #sidenav a.navlink{display:block;color:var(--fg);text-decoration:none;padding:.3em .4em;border-radius:6px;font-weight:600}\
  #sidenav a.navlink.cur{background:var(--card);color:var(--accent)}\
  #sidenav .navp{color:var(--muted);font-size:.72rem;float:right;font-weight:400}\
  #sidenav .navsub{display:flex;flex-wrap:wrap;gap:4px;padding:0 .4em .3em}\
  #sidenav .navsub a{font-size:.72rem;color:var(--muted);text-decoration:none;padding:.05em .35em;border:1px solid var(--border);border-radius:8px}\
  #sidenav .navsub a:hover{color:var(--accent);border-color:var(--accent)}\
 }\
 .target{background:var(--card);border-radius:10px;padding:.7em .9em;margin:.6em 0}\
 @media (min-width:768px){body{max-width:880px;font-size:1.05rem}h1{font-size:1.5rem}}\
 @media (min-width:1250px){body{max-width:720px}}";

/// Shared audio speed control: a global rate bar (persisted) plus per-player
/// cycle buttons. Expects `.speedbar button[data-s]` and `.spd` next to audio.
pub const MEDIA_JS: &str = r#"
const RATES=[1,0.75,0.5,1.25];
function setAllRate(r){
  document.querySelectorAll('audio').forEach(a=>a.playbackRate=r);
  document.querySelectorAll('.speedbar button').forEach(b=>b.classList.toggle('on',parseFloat(b.dataset.s)===r));
  document.querySelectorAll('.spd').forEach(b=>b.textContent=r+'x');
  localStorage.setItem('nd_rate',String(r));
}
document.querySelectorAll('.speedbar button').forEach(b=>b.onclick=()=>setAllRate(parseFloat(b.dataset.s)));
document.querySelectorAll('.spd').forEach(b=>{
  b.onclick=()=>{
    const a=b.parentElement.querySelector('audio'); if(!a) return;
    const i=(RATES.indexOf(a.playbackRate)+1)%RATES.length;
    a.playbackRate=RATES[i]; b.textContent=RATES[i]+'x';
  };
});
const savedRate=parseFloat(localStorage.getItem('nd_rate')||'1');
if(savedRate!==1) setAllRate(savedRate);
"#;

pub fn speedbar_html() -> &'static str {
    "<div class=speedbar>速度: \
     <button data-s=\"0.5\">0.5x</button><button data-s=\"0.75\">0.75x</button>\
     <button data-s=\"1\" class=on>1x</button><button data-s=\"1.25\">1.25x</button></div>"
}

/// JS shared by practice/book pages: record buttons, done checkboxes, attempt
/// slots, progress restore, continue-where-I-left-off link.
/// Expects `window.__MATERIAL`. Fires `nd:answered` after a successful score.
pub const RECORDER_JS: &str = r#"
const M = window.__MATERIAL;
let mediaRecorder = null, chunks = [], curBtn = null;
function escHtml(s){const d=document.createElement('div');d.textContent=s;return d.innerHTML;}
// --- tap-to-pronounce (vocab words, examples, phrase chips) ---
let sayAudio=null;
document.addEventListener('click',e=>{
  const b=e.target.closest('.say,.saybtn'); if(!b) return;
  const text=b.dataset.say; if(!text) return;
  e.preventDefault();
  if(!sayAudio) sayAudio=new Audio();
  sayAudio.src='/api/tts?text='+encodeURIComponent(text);
  sayAudio.playbackRate=parseFloat(localStorage.getItem('nd_rate')||'1');
  sayAudio.play().catch(()=>{});
});
function renderResult(j){
  let h = '<div><b>Score: '+j.score+'</b>/100';
  if(j.recording_url) h += ' <audio controls preload=none src="'+j.recording_url+'" title="回放我的录音"></audio>';
  h += '</div>';
  if(j.alignment && j.alignment.length){
    h += '<div class=align>' + j.alignment.map(a=>{
      if(a.op==='match') return escHtml(a.r);
      if(a.op==='sub') return '<span class=sub title="你说: '+escHtml(a.h||'')+'">'+escHtml(a.r)+'</span>';
      if(a.op==='miss') return '<span class=miss>'+escHtml(a.r)+'</span>';
      return '<span class=extra>'+escHtml(a.h||'')+'</span>';
    }).join(' ') + '</div>';
  } else if(j.transcript) {
    h += '<div>Heard: '+escHtml(j.transcript)+'</div>';
  }
  if(j.missed && j.missed.length) h += '<div>漏读: '+escHtml(j.missed.join(', '))+'</div>';
  if(j.keywords_missing && j.keywords_missing.length) h += '<div>Missing keywords: '+escHtml(j.keywords_missing.join(', '))+'</div>';
  if(j.near_misses && j.near_misses.length) h += '<div class=note>⚠️ 接近但不对（不算用上）: '+escHtml(j.near_misses.join('; '))+'</div>';
  if(j.targets_unused && j.targets_unused.length) h += '<div>没用上的目标语言: '+escHtml(j.targets_unused.join(', '))+'</div>';
  if(j.note) h += '<div class=note>'+escHtml(j.note)+'</div>';
  if(j.feedback) h += '<div class=fb>'+escHtml(j.feedback)+'</div>';
  return h;
}
function fillAttempt(item, j){
  const at=document.getElementById('at-'+item); if(!at) return;
  const slot=[...at.children].find(s=>!s.classList.contains('hit'));
  if(!slot) return;
  slot.textContent=j.score; slot.classList.add('hit');
}
function fillAttempts(item, attempts){
  const at=document.getElementById('at-'+item); if(!at||!attempts) return;
  const slots=[...at.children];
  attempts.slice(0,slots.length).forEach((a,i)=>{
    if(a && a.score!=null){ slots[i].textContent=a.score; slots[i].classList.add('hit'); }
  });
}
async function toggleRecord(btn){
  if(mediaRecorder && mediaRecorder.state==='recording'){ mediaRecorder.stop(); return; }
  const item = btn.dataset.item;
  try{
    const stream = await navigator.mediaDevices.getUserMedia({audio:true});
    chunks = [];
    mediaRecorder = new MediaRecorder(stream);
    curBtn = btn;
    mediaRecorder.ondataavailable = e => chunks.push(e.data);
    mediaRecorder.onstop = async () => {
      stream.getTracks().forEach(t=>t.stop());
      btn.classList.remove('recording'); btn.textContent = btn.dataset.label || '🎙 Record';
      const blob = new Blob(chunks, {type: mediaRecorder.mimeType || 'audio/mp4'});
      const r = document.getElementById('r-'+item);
      if(blob.size < 1000){
        r.style.display='block';
        r.textContent='录音是空的，没有上传。请重试：确认麦克风没被别的应用占用，开始录音后说 2 秒以上再点 Stop。';
        return;
      }
      const fd = new FormData();
      fd.append('material', M); fd.append('item', item);
      if(btn.dataset.question){ fd.append('question', btn.dataset.question); fd.append('round', btn.dataset.round||'2'); }
      fd.append('file', blob, 'answer.m4a');
      r.style.display='block'; r.textContent='Scoring...';
      try{
        const resp = await fetch('/api/answer', {method:'POST', body:fd});
        const j = await resp.json();
        if(j.error){ r.textContent = 'Error: '+j.error; }
        else{
          r.innerHTML = renderResult(j);
          fillAttempt(item, j);
          markDone(item, true);
          document.dispatchEvent(new CustomEvent('nd:answered',{detail:{item:item,resp:j}}));
        }
      }catch(e){ r.textContent = 'Upload failed: '+e; }
    };
    mediaRecorder.start();
    btn.classList.add('recording'); btn.textContent='⏹ Stop';
  }catch(e){ alert('Microphone unavailable: '+e.message+' (mic needs HTTPS — open the https:// address)'); }
}
async function markDone(item, done){
  document.querySelectorAll('.donebox input[data-item="'+item+'"]').forEach(b=>b.checked=done);
  const el=document.getElementById(item);
  if(el){ el.classList.toggle('done', done); el.classList.toggle('open', done); }
  window.ndUpdate && window.ndUpdate();
  try{ await fetch('/api/progress', {method:'POST', headers:{'Content-Type':'application/json'},
    body: JSON.stringify({material:M, item, done})}); }catch(e){}
}
// Done items stay collapsed on load; tap the title to expand/collapse.
document.addEventListener('click', e=>{
  const t = e.target.closest('.qtitle'); if(!t) return;
  const item = t.parentElement;
  if(!item || !item.classList.contains('item') || !item.classList.contains('done')) return;
  if(e.target.closest('.say,.saybtn,a,input,button,audio')) return;
  item.classList.toggle('open');
});
async function loadProgress(){
  try{
    const j = await (await fetch('/api/progress?material='+encodeURIComponent(M))).json();
    (j.done||[]).forEach(id=>{
      document.querySelectorAll('.donebox input[data-item="'+id+'"]').forEach(b=>b.checked=true);
      document.getElementById(id)?.classList.add('done');
    });
    // Restore the latest score/playback/feedback for each answered item.
    try{
      const rec = await (await fetch('/api/records?material='+encodeURIComponent(M))).json();
      Object.entries(rec.records||{}).forEach(([id, r])=>{
        const el = document.getElementById('r-'+id);
        if(el && r.score != null){ el.style.display='block'; el.innerHTML = renderResult(r); }
        fillAttempts(id, r.attempts);
      });
    }catch(e){}
    const next = [...document.querySelectorAll('.item')].find(el=>!el.classList.contains('done'));
    const c = document.getElementById('continue');
    if(next && c){
      c.onclick = (e)=>{
        e.preventDefault();
        const ch = next.closest('.chapter');
        if(ch && window.showCh) showCh(ch.dataset.ch, false);
        next.scrollIntoView({block:'center'});
      };
      c.style.display='inline-block';
    }
    window.ndUpdate && window.ndUpdate();
  }catch(e){}
}
document.addEventListener('click', e=>{ if(e.target.classList && e.target.classList.contains('recbtn')) toggleRecord(e.target); });
document.addEventListener('change', e=>{ if(e.target.classList && e.target.classList.contains('donebox-input')) markDone(e.target.dataset.item, e.target.checked); });
loadProgress();
"#;

/// One entry in the practice-page navigation menu.
struct NavEntry {
    anchor: String,
    label: String,
    title: String,
    subs: Vec<(String, String)>,
}

/// Floating section menu: sticky chip bar on phones, fixed sidebar (with
/// per-topic progress) on wide screens.
fn render_nav(nav: &[NavEntry]) -> String {
    let mut chips = String::from("<nav id=topnav>");
    let mut side = String::from(
        "<aside id=sidenav><div class=meta style=\"padding:.2em .4em\">📍 导航 · 总进度 <b id=navtotal></b></div>",
    );
    for e in nav {
        chips += &format!(
            "<a class=navlink data-sec=\"{}\" href=\"#{}\">{}</a>",
            e.anchor, e.anchor, e.label
        );
        side += &format!(
            "<a class=navlink data-sec=\"{}\" href=\"#{}\" title=\"{}\">{} {} <span class=navp data-sec=\"{}\"></span></a><div class=navsub>",
            e.anchor,
            e.anchor,
            esc(&e.title),
            e.label,
            esc(&e.title),
            e.anchor
        );
        for (anchor, label) in &e.subs {
            side += &format!("<a href=\"#{}\">{}</a>", anchor, label);
        }
        side += "</div>";
    }
    chips += "</nav>";
    side += "</aside>";
    chips + &side
}

/// Record button + done checkbox + (optional) attempt slots + result area.
pub fn item_controls(id: &str, voice: bool) -> String {
    item_controls_attrs(id, voice, 0, "")
}

pub fn item_controls_attrs(id: &str, voice: bool, attempts: u8, extra_attrs: &str) -> String {
    let mut s = String::from("<div class=controls>");
    if voice {
        s += &format!(
            "<button class=recbtn data-item=\"{id}\" {extra_attrs}>🎙 Record</button>"
        );
    }
    if attempts > 1 {
        s += &format!("<span class=attempts id=\"at-{id}\">");
        for k in 1..=attempts {
            s += &format!("<span>{k}</span>");
        }
        s += "</span>";
    }
    s += &format!(
        "<label class=donebox><input class=donebox-input type=checkbox data-item=\"{id}\"> done</label></div><div class=result id=\"r-{id}\"></div>"
    );
    s
}

fn audio_row(src: &str) -> String {
    format!(
        "<div class=audiorow><audio controls preload=none src=\"{}\"></audio><button class=spd>1x</button></div>",
        esc(src)
    )
}

/// Self-contained mobile practice page: gist work for the headlines brief,
/// target-language panels, chunked practice, retell, 2-round discussion.
#[allow(clippy::too_many_arguments)]
fn render_html(
    meta: &bilibili::Meta,
    topics: &[Topic],
    topic_sents: &[Vec<Sent>],
    enriches: &[TopicEnrich],
    bvid: &str,
    today: NaiveDate,
    material: &str,
    pc: &PracticeConfig,
) -> String {
    let mut h = format!(
        "<!DOCTYPE html><html lang=en><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>{date} News Practice</title><style>{APP_CSS}</style></head><body>\
         <h1>{date} News Practice</h1>\
         <p class=meta><a href=\"https://www.bilibili.com/video/{bvid}\">{title}</a> · {mins}:{secs:02} · {n} topics · <a href=\"/\">← 首页</a></p>\
         <h3>▶ 完整新闻</h3>{full_audio}\
         {speedbar}\
         <p><a id=continue class=ghost style=\"display:none\" href=\"#\">继续上次 →</a></p>\
         {{NAV}}",
        date = today.format("%Y-%m-%d"),
        bvid = bvid,
        title = esc(&meta.title),
        mins = meta.duration / 60,
        secs = meta.duration % 60,
        n = topics.len(),
        full_audio = audio_row("full.m4a"),
        speedbar = speedbar_html()
    );

    let mut nav: Vec<NavEntry> = Vec::new();
    for (i, t) in topics.iter().enumerate() {
        let tn = i + 1;
        let clip = format!("clips/{:02}-{}.mp3", tn, slugify(&t.title));
        let sents = &topic_sents[i];
        let enr = enriches.get(i).cloned().unwrap_or_default();

        if enrich::is_brief(t) {
            nav.push(NavEntry {
                anchor: "sec-brief".into(),
                label: "📰".into(),
                title: "Headlines Brief".into(),
                subs: vec![
                    (format!("t{tn}-order"), "排序".into()),
                    (format!("t{tn}-gist"), "总结".into()),
                ],
            });
            h += &format!(
                "<section class=topic id=\"sec-brief\"><h2>📰 Headlines Brief</h2><p class=meta>{} · listen for the gist first — don't peek at the text</p>{}",
                esc(&t.title),
                audio_row(&clip)
            );
            // 1. Order game: tap the headlines in the order you heard them.
            let order_id = format!("t{tn}-order");
            let mut lines: Vec<(usize, &str)> = sents
                .iter()
                .enumerate()
                .map(|(k, s)| (k, s.text.as_str()))
                .collect();
            // Simple deterministic shuffle (page is regenerated per practice).
            let n_lines = lines.len();
            lines.rotate_left(n_lines / 2);
            lines.reverse();
            h += &format!(
                "<div class=item id=\"{order_id}\"><h3 class=qtitle>1. Gist ① Tap the stories in the order you hear them ({})</h3>\
                 <div class=ordergame data-item=\"{order_id}\" data-n=\"{}\">",
                sents.len(),
                lines.len()
            );
            for (k, text) in &lines {
                h += &format!(
                    "<button class=ordbtn data-pos=\"{}\"><b class=ordnum></b> {}</button>",
                    k,
                    esc(text)
                );
            }
            h += "<p class=ordmsg></p><button class=\"ghost ordreset\" type=button>Reset</button></div>";
            h += &item_controls(&order_id, false);
            h += "</div>";
            // 2. Blind summary.
            let gist_id = format!("t{tn}-gist");
            h += &format!(
                "<div class=item id=\"{gist_id}\"><h3 class=qtitle>2. Gist ② Blind Summary</h3>\
                 <p>Listen again, then sum up today's main stories in 1-2 sentences without looking.</p>"
            );
            h += &item_controls(&gist_id, true);
            h += "</div></section>";
            continue;
        }

        // Regular topic.
        let n_chunks = make_chunks(sents, pc.max_chunks).len();
        let mut subs: Vec<(String, String)> = vec![(format!("sec-t{tn}-target"), "🎯".into())];
        for ci in 0..n_chunks {
            subs.push((format!("sec-t{tn}-p{ci}"), format!("P{}", ci + 1)));
        }
        subs.push((format!("t{tn}-retell"), "🗣".into()));
        subs.push((format!("t{tn}-discuss"), "💬".into()));
        nav.push(NavEntry {
            anchor: format!("sec-t{tn}"),
            label: format!("T{tn}"),
            title: t.title.clone(),
            subs,
        });
        h += &format!(
            "<section class=topic id=\"sec-t{tn}\"><div class=chhead><h2>Topic {tn}: {}</h2></div>{}",
            esc(&t.title),
            audio_row(&clip)
        );

        // Target language panel (static input material).
        if !enr.advanced.is_empty() || !enr.phrases.is_empty() || !enr.transitions.is_empty() {
            h += &format!("<div class=target id=\"sec-t{tn}-target\"><h3>🎯 Target Language</h3><p class=meta>Learn these first — use them in the output tasks below</p>");
            if !enr.advanced.is_empty() {
                h += "<table class=vtab><tr><th>Word</th><th>POS</th><th>Meaning</th></tr>";
                for v in &enr.advanced {
                    h += &format!(
                        "<tr><td><b>{}</b> <button class=saybtn data-say=\"{}\" title=\"pronounce\">🔊</button><br><span class=meta>{}</span> <button class=saybtn data-say=\"{}\" title=\"hear example\">🔊</button></td><td>{}</td><td class=zh>{}</td></tr>",
                        esc(&v.word),
                        esc(&v.word),
                        esc(&v.example),
                        esc(&v.example),
                        esc(&v.pos),
                        esc(&v.zh)
                    );
                }
                h += "</table>";
            }
            if !enr.phrases.is_empty() {
                h += "<table class=vtab><tr><th>Useful phrase</th><th>Meaning</th></tr>";
                for g in &enr.phrases {
                    h += &format!(
                        "<tr><td><span class=say data-say=\"{}\">{}</span></td><td class=zh>{}</td></tr>",
                        esc(&g.text),
                        esc(&g.text),
                        esc(&g.zh)
                    );
                }
                h += "</table>";
            }
            if !enr.transitions.is_empty() {
                h += "<table class=vtab><tr><th>Linking word</th><th>Meaning</th></tr>";
                for g in &enr.transitions {
                    h += &format!(
                        "<tr><td><span class=say data-say=\"{}\">{}</span></td><td class=zh>{}</td></tr>",
                        esc(&g.text),
                        esc(&g.text),
                        esc(&g.zh)
                    );
                }
                h += "</table>";
            }
            h += "</div>";
        }

        // Vocab-in-use speaking items.
        for (k, v) in enr.advanced.iter().take(pc.vocab_items).enumerate() {
            let id = format!("t{tn}-vocab-{k}");
            h += &format!(
                "<div class=item id=\"{id}\"><p class=qtitle>✏️ Use <b>{}</b> <button class=saybtn data-say=\"{}\" title=\"pronounce\">🔊</button> in a sentence about this story <span class=meta>({})</span></p>",
                esc(&v.word),
                esc(&v.word),
                esc(&v.zh)
            );
            h += &item_controls(&id, true);
            h += "</div>";
        }

        // Chunked practice.
        for (ci, c) in make_chunks(sents, pc.max_chunks).iter().enumerate() {
            let chunk_audio = format!("clips/chunks/t{tn}-c{ci}.mp3");
            let chunk_text = c
                .sents
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let ckw = chunk_keywords(&chunk_text, 6);
            h += &format!(
                "<h3 id=\"sec-t{tn}-p{ci}\">Part {} <span class=ts>[{} – {}]</span></h3>{}",
                ci + 1,
                clip_ts(c.start - t.start),
                clip_ts(c.end - t.start),
                audio_row(&chunk_audio)
            );
            // ① Bullets
            let bid = format!("t{tn}-c{ci}-bullets");
            h += &format!(
                "<h4 class=step>① Bullets: listen, then say the key points (one sentence each)</h4>\
                 <div class=item id=\"{bid}\">"
            );
            h += &item_controls(&bid, true);
            h += "</div>";
            // ② Shadowing (best sentences only — keeps a day's set finishable)
            h += "<h4 class=step>② Shadowing: repeat the selected sentences with the same rhythm and intonation (3 attempts each)</h4>";
            for (k, s) in select_shadow(c, &ckw, pc.shadow_per_chunk).iter().enumerate() {
                let id = format!("t{tn}-c{ci}-shadow-{k}");
                h += &format!(
                    "<div class=item id=\"{id}\"><p class=qtitle><span class=ts>[{}]</span> {}</p>{}",
                    clip_ts(s.start - t.start),
                    esc(&s.text),
                    audio_row(&format!("clips/sent/t{tn}-{:02}.mp3", s.idx))
                );
                h += &item_controls_attrs(&id, true, 3, "");
                h += "</div>";
            }
            // Dictation
            let did = format!("t{tn}-c{ci}-dictation");
            if let Some(dictation) = dictation_for_chunk(c, &ckw, &format!("clips/sent/t{tn}-"), pc.dictation_per_chunk) {
                h += &format!(
                    "<h4 class=step>③ Dictation: listen and fill in the missing words</h4>\
                     <div class=item id=\"{did}\">"
                );
                for (di, dd) in dictation.iter().enumerate() {
                    h += &audio_row(&dd.audio);
                    h += "<p class=dict>";
                    let parts: Vec<&str> = dd.text.split("_____").collect();
                    for (pi, part) in parts.iter().enumerate() {
                        h += &esc(part);
                        if pi < dd.answers.len() {
                            h += &format!(
                                "<input data-ans=\"{}\" data-did=\"{did}-{di}\" autocomplete=off autocapitalize=off spellcheck=false>",
                                esc(&dd.answers[pi])
                            );
                        }
                    }
                    h += "</p>";
                }
                h += &format!(
                    "<button class=\"ghost dict-check\" data-item=\"{did}\" type=button>Check</button><span class=dictmsg></span>"
                );
                h += &item_controls(&did, false);
                h += "</div>";
            }
        }

        // Retell with target language.
        let rid = format!("t{tn}-retell");
        h += &format!(
            "<div class=item id=\"{rid}\"><h3 class=qtitle>🗣 Retell the Story</h3><p>{}</p>",
            esc(&t.summary)
        );
        let targets = enr.targets();
        if !targets.is_empty() {
            h += "<p><b>Use this target language:</b> <span class=meta>(tap to hear)</span></p><div class=chips>";
            for tg in &targets {
                h += &format!("<span class=say data-say=\"{}\">{}</span>", esc(tg), esc(tg));
            }
            h += "</div>";
        }
        h += &item_controls(&rid, true);
        h += "</div>";

        // Discussion (2 rounds; follow-up generated after round 1).
        let q = if enr.question.is_empty() {
            t.questions.first().cloned().unwrap_or_default()
        } else {
            enr.question.clone()
        };
        if !q.is_empty() {
            let did = format!("t{tn}-discuss");
            h += &format!(
                "<div class=item id=\"{did}\"><h3 class=qtitle>💬 Discussion (2 rounds — round 2 follows up on your answer)</h3><p><b>Round 1:</b> {}</p>",
                esc(&q)
            );
            h += &item_controls_attrs(&did, true, 0, "data-rounds=\"2\"");
            h += "</div>";
        }
        h += "</section>";
    }
    let nav_html = render_nav(&nav);
    h = h.replace("{NAV}", &nav_html);
    h += &format!(
        "<script>window.__MATERIAL={material_json};</script><script>{RECORDER_JS}</script><script>{NEWS_JS}</script><script>{MEDIA_JS}</script></body></html>",
        material_json = serde_json::to_string(material).unwrap_or_else(|_| "\"\"".into())
    );
    h
}

/// News-practice-only JS: interactive dictation, headline ordering game,
/// discussion follow-up round.
const NEWS_JS: &str = r#"
// --- section nav: per-topic progress + scroll spy ---
window.ndUpdate=function(){
  let td=0,tt=0;
  document.querySelectorAll('section.topic').forEach(sec=>{
    const t=sec.querySelectorAll('.item').length, d=sec.querySelectorAll('.item.done').length;
    td+=d; tt+=t;
    document.querySelectorAll('.navp[data-sec="'+sec.id+'"]').forEach(el=>el.textContent=d+'/'+t);
  });
  const nt=document.getElementById('navtotal'); if(nt) nt.textContent=td+'/'+tt;
};
const ndObs=new IntersectionObserver(es=>{
  es.forEach(en=>{ if(en.isIntersecting){
    document.querySelectorAll('a.navlink').forEach(l=>l.classList.toggle('cur',l.dataset.sec===en.target.id));
  }});
},{rootMargin:'-30% 0px -60% 0px'});
document.querySelectorAll('section.topic').forEach(s=>ndObs.observe(s));
window.ndUpdate();
// --- interactive dictation ---
document.querySelectorAll('.dict-check').forEach(btn=>btn.onclick=()=>{
  const box=btn.closest('.item'); let all=true;
  box.querySelectorAll('input[data-ans]').forEach(inp=>{
    const norm=s=>s.trim().toLowerCase().replace(/[^a-z0-9'-]/g,'');
    const ok=norm(inp.value)===norm(inp.dataset.ans);
    inp.classList.toggle('ok',ok); inp.classList.toggle('bad',!ok);
    if(!ok) all=false;
  });
  const msg=box.querySelector('.dictmsg');
  if(all){ msg.textContent=' ✅ All correct'; markDone(box.id,true); }
  else msg.textContent=' Red ones are wrong — listen again';
});
// --- headline ordering game ---
document.querySelectorAll('.ordergame').forEach(og=>{
  const msg=og.querySelector('.ordmsg');
  const btns=[...og.querySelectorAll('.ordbtn')];
  let seq=[];
  btns.forEach(b=>b.onclick=()=>{
    if(b.classList.contains('sel'))return;
    b.classList.add('sel'); seq.push(+b.dataset.pos);
    b.querySelector('.ordnum').textContent=seq.length+'. ';
    if(seq.length===btns.length){
      const ok=seq.every((p,i)=>p===i);
      if(ok){ msg.textContent='✅ Perfect order — nice gist work'; markDone(og.dataset.item,true); }
      else msg.textContent='❌ Not quite — hit Reset and listen again';
    }else msg.textContent=seq.length+' / '+btns.length+' picked';
  });
  og.querySelector('.ordreset').onclick=()=>{
    seq=[]; msg.textContent='';
    btns.forEach(b=>{b.classList.remove('sel');b.querySelector('.ordnum').textContent='';});
  };
});
// --- discussion follow-up (round 2) ---
document.addEventListener('nd:answered', async e=>{
  const {item,resp}=e.detail;
  const btn=document.querySelector('.recbtn[data-item="'+item+'"][data-rounds="2"]');
  if(!btn||btn.dataset.done2==='1'||!resp.transcript) return;
  btn.dataset.done2='1';
  const box=document.getElementById(item);
  const p=document.createElement('p'); p.textContent='🎧 Generating a follow-up question...'; box.appendChild(p);
  try{
    const r=await(await fetch('/api/discuss/followup',{method:'POST',headers:{'Content-Type':'application/json'},
      body:JSON.stringify({material:M,item:item,question:box.querySelector('p b')?box.querySelector('p').textContent:'',transcript:resp.transcript})})).json();
    if(r.question){
      p.innerHTML='<b>Round 2 (follow-up):</b> '+escHtml(r.question);
      const b2=document.createElement('button');
      b2.className='recbtn'; b2.textContent='🎙 Round 2';
      b2.dataset.item=item; b2.dataset.question=r.question; b2.dataset.round='2'; b2.dataset.label='🎙 Round 2';
      box.querySelector('.controls').appendChild(b2);
    }else p.remove();
  }catch(err){ p.remove(); }
});
"#;

// ---------- shared helpers ----------

/// Merge whisper breath-group segments into complete sentences.
/// Returns (start, end, text) triples using the segment boundaries; a sentence
/// closes on . ! ? (optionally followed by a closing quote/paren).
pub fn merge_sentences(segs: &[&Segment]) -> Vec<(f64, f64, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut start = 0.0f64;
    let mut end = 0.0f64;
    for s in segs {
        if cur.is_empty() {
            start = s.start;
        } else {
            cur.push(' ');
        }
        end = s.end;
        cur.push_str(&s.text);
        let t = cur.trim_end();
        let last = t.chars().last().unwrap_or(' ');
        let closes = matches!(last, '.' | '!' | '?')
            || (matches!(last, '"' | ')' | ']')
                && t.len() >= 2
                && matches!(t.chars().nth(t.len() - 2), Some('.' | '!' | '?')));
        if closes {
            out.push((start, end, t.to_string()));
            cur.clear();
        }
    }
    let t = cur.trim();
    if !t.is_empty() {
        out.push((start, end, t.to_string()));
    }
    out
}

/// Format seconds inside a clip as m:ss.
fn clip_ts(t: f64) -> String {
    let t = t.max(0.0) as u64;
    format!("{}:{:02}", t / 60, t % 60)
}

/// Append the practice set to review-schedule.md on the Ebbinghaus dates,
/// creating date sections (sorted) when needed.
fn update_review_schedule(
    cfg: &Config,
    dir_name: &str,
    title: &str,
    today: NaiveDate,
) -> Result<()> {
    let path = cfg.review_schedule();
    let content = fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;

    let mut preamble: Vec<String> = Vec::new();
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut in_section = false;
    for line in content.lines() {
        let date = line
            .strip_prefix("## ")
            .and_then(|h| NaiveDate::parse_from_str(&h.trim()[..h.trim().len().min(10)], "%Y-%m-%d").ok());
        match date {
            Some(d) => {
                sections.push((d.format("%Y-%m-%d").to_string(), vec![line.to_string()]));
                in_section = true;
            }
            None if !in_section => preamble.push(line.to_string()),
            None => sections
                .last_mut()
                .expect("in_section guarantees a section")
                .1
                .push(line.to_string()),
        }
    }

    for (k, offset) in REVIEW_INTERVALS_DAYS.iter().enumerate() {
        let date = (today + Duration::days(*offset))
            .format("%Y-%m-%d")
            .to_string();
        let entry = format!(
            "- [ ] news-practice/{}/practice.md ({}) | Review {}",
            dir_name,
            title,
            k + 1
        );
        match sections.iter_mut().find(|(d, _)| *d == date) {
            Some((_, lines)) => {
                if !lines.iter().any(|l| l.contains(dir_name) && l.ends_with(&format!("Review {}", k + 1))) {
                    // Insert before trailing blank lines.
                    let pos = lines
                        .iter()
                        .rposition(|l| !l.trim().is_empty())
                        .map(|p| p + 1)
                        .unwrap_or(lines.len());
                    lines.insert(pos, entry);
                }
            }
            None => {
                let section = vec![format!("## {date}"), String::new(), entry, String::new()];
                let pos = sections
                    .iter()
                    .position(|(d, _)| *d > date)
                    .unwrap_or(sections.len());
                sections.insert(pos, (date, section));
            }
        }
    }

    let mut out = preamble.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    for (_, lines) in &sections {
        out.push_str(&lines.join("\n"));
        out.push('\n');
    }
    fs::write(&path, out)?;
    let _ = Path::new(&path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(start: f64, end: f64, text: &str, idx: usize) -> Sent {
        Sent { start, end, text: text.into(), idx }
    }

    #[test]
    fn chunks_group_by_count_and_time() {
        // 10 sentences of ~5s each → 4+4+2 by count; none may exceed 45s.
        let sents: Vec<Sent> = (0..10)
            .map(|k| sent(k as f64 * 5.0, k as f64 * 5.0 + 4.0, "x", k))
            .collect();
        let chunks = make_chunks(&sents, 8);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].sents.len(), 4);
        assert_eq!(chunks[2].sents.len(), 2);
        assert_eq!(chunks[0].start, 0.0);
        assert_eq!(chunks[2].end, 49.0);
    }

    #[test]
    fn chunks_split_on_time() {
        // 10s sentences → a new chunk after 4 (40s), never over 45s.
        let sents: Vec<Sent> = (0..6)
            .map(|k| sent(k as f64 * 10.0, k as f64 * 10.0 + 9.0, "x", k))
            .collect();
        let chunks = make_chunks(&sents, 8);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].sents.len(), 4);
    }

    #[test]
    fn chunks_capped_at_eight() {
        let sents: Vec<Sent> = (0..40)
            .map(|k| sent(k as f64 * 2.0, k as f64 * 2.0 + 1.5, "x", k))
            .collect();
        let chunks = make_chunks(&sents, 8);
        assert!(chunks.len() <= 8, "got {}", chunks.len());
        assert_eq!(
            chunks.iter().map(|c| c.sents.len()).sum::<usize>(),
            40,
            "no sentence may be dropped"
        );
    }

    #[test]
    fn keywords_skip_stopwords_and_keep_case() {
        let kws = chunk_keywords(
            "Alphabet plunged about Tuesday. The alphabet of losses was huge, says an analyst.",
            5,
        );
        assert!(kws.iter().any(|k| k.to_lowercase() == "alphabet"));
        assert!(!kws.iter().any(|k| k.to_lowercase() == "about"));
        assert!(kws.iter().any(|k| k == "Alphabet"), "first occurrence case kept");
    }

    #[test]
    fn dictation_blanks_keywords_first() {
        let (text, answers) = dictation_blank(
            "BP posted better than expected profits amid volatility in energy markets.",
            &["volatility".into(), "profits".into()],
        )
        .unwrap();
        assert_eq!(text.matches("_____").count(), answers.len());
        assert!(answers.contains(&"volatility".to_string()));
        assert!(answers.contains(&"profits".to_string()));
        assert!(!text.contains("volatility"));
        // Punctuation around blanks is preserved.
        assert!(text.contains("markets."));
    }

    #[test]
    fn dictation_preserves_punctuation() {
        let (text, answers) =
            dictation_blank("Investors, however, remained cautious.", &["however".into()])
                .unwrap();
        assert!(answers.contains(&"however".to_string()));
        // The comma after the blanked word survives.
        assert!(text.contains("_____,"), "got: {text}");
        assert!(text.ends_with("cautious."));
    }

    #[test]
    fn dictation_none_when_too_short() {
        assert!(dictation_blank("Oil rose.", &[]).is_none());
    }

    #[test]
    fn merges_breath_groups_into_sentences() {
        let segs = [
            Segment { start: 0.0, end: 1.0, text: "top stories today officials".into(), avg_logprob: None },
            Segment { start: 1.0, end: 2.0, text: "meet to thrash out what an".into(), avg_logprob: None },
            Segment { start: 2.0, end: 3.0, text: "associate membership might look like.".into(), avg_logprob: None },
            Segment { start: 3.0, end: 4.0, text: "Britain said it was sending help.".into(), avg_logprob: None },
        ];
        let refs: Vec<&Segment> = segs.iter().collect();
        let merged = merge_sentences(&refs);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].2, "top stories today officials meet to thrash out what an associate membership might look like.");
        assert_eq!(merged[1].2, "Britain said it was sending help.");
        assert_eq!(merged[1].0, 3.0);
        assert_eq!(merged[0].1, 3.0);
        assert_eq!(merged[1].1, 4.0);
    }
}
