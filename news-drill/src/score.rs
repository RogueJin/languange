use crate::config::Config;
use crate::omlx::Omlx;
use crate::practice::Item;
use crate::users;
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Lowercase, keep letters/digits/apostrophes, split into words.
pub fn normalize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '\'' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .map(String::from)
        .collect()
}

/// One aligned token pair in the reference-vs-heard comparison.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Aligned {
    pub op: &'static str, // match | sub | miss | extra
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h: Option<String>,
}

/// Word-level Levenshtein alignment. Returns (score 0-100, alignment).
/// Score = 100 * (1 - (miss + 0.5*sub) / ref_len); extra words don't hurt.
pub fn align_words(reference: &str, heard: &str) -> (u32, Vec<Aligned>) {
    let r = normalize(reference);
    let h = normalize(heard);
    let (n, m) = (r.len(), h.len());
    // dp[i][j] = edit distance between r[i..] and h[j..] (match 0, sub/del/ins 1)
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        dp[i][m] = (n - i) as u32;
    }
    for j in (0..m).rev() {
        dp[n][j] = (m - j) as u32;
    }
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if r[i] == h[j] {
                dp[i + 1][j + 1]
            } else {
                1 + (dp[i + 1][j + 1]).min(dp[i + 1][j]).min(dp[i][j + 1])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if r[i] == h[j] {
            out.push(Aligned {
                op: "match",
                r: Some(r[i].clone()),
                h: None,
            });
            i += 1;
            j += 1;
        } else if dp[i][j] == 1 + dp[i + 1][j + 1] {
            out.push(Aligned {
                op: "sub",
                r: Some(r[i].clone()),
                h: Some(h[j].clone()),
            });
            i += 1;
            j += 1;
        } else if dp[i][j] == 1 + dp[i + 1][j] {
            out.push(Aligned {
                op: "miss",
                r: Some(r[i].clone()),
                h: None,
            });
            i += 1;
        } else {
            out.push(Aligned {
                op: "extra",
                r: None,
                h: Some(h[j].clone()),
            });
            j += 1;
        }
    }
    while i < n {
        out.push(Aligned {
            op: "miss",
            r: Some(r[i].clone()),
            h: None,
        });
        i += 1;
    }
    while j < m {
        out.push(Aligned {
            op: "extra",
            r: None,
            h: Some(h[j].clone()),
        });
        j += 1;
    }
    let (mut subs, mut misses) = (0usize, 0usize);
    for a in &out {
        match a.op {
            "sub" => subs += 1,
            "miss" => misses += 1,
            _ => {}
        }
    }
    let score = if n == 0 {
        0
    } else {
        ((1.0 - (misses as f64 + 0.5 * subs as f64) / n as f64).max(0.0) * 100.0).round() as u32
    };
    (score, out)
}

/// Words that were substituted or missed (for coach feedback).
fn wrong_words(alignment: &[Aligned]) -> Vec<String> {
    alignment
        .iter()
        .filter(|a| a.op == "sub" || a.op == "miss")
        .map(|a| match a.op {
            "sub" => format!("{}(读成了 {})", a.r.clone().unwrap(), a.h.clone().unwrap()),
            _ => a.r.clone().unwrap(),
        })
        .collect()
}

/// Character-based diff for Japanese (no word boundaries). Score = matched
/// characters / reference characters; missed/extra are returned as compact
/// strings of the differing characters.
pub fn char_diff(reference: &str, heard: &str) -> (u32, Vec<String>, Vec<String>) {
    fn chars(s: &str) -> Vec<char> {
        s.chars()
            .filter(|c| {
                !c.is_whitespace()
                    && !matches!(c, '。' | '、' | '！' | '？' | '!' | '?' | '.' | ',' | '，' | '「' | '」')
            })
            .collect()
    }
    let ref_chars = chars(reference);
    let heard_chars = chars(heard);
    let mut counts: HashMap<char, i64> = HashMap::new();
    for c in &ref_chars {
        *counts.entry(*c).or_default() += 1;
    }
    for c in &heard_chars {
        *counts.entry(*c).or_default() -= 1;
    }
    let missed_n: i64 = counts.values().filter(|v| **v > 0).sum();
    let matched = ref_chars.len() as i64 - missed_n;
    let score = if ref_chars.is_empty() {
        0
    } else {
        (matched.max(0) as f64 / ref_chars.len() as f64 * 100.0).round() as u32
    };
    let missed: Vec<String> = vec![counts
        .iter()
        .filter(|(_, v)| **v > 0)
        .map(|(c, v)| c.to_string().repeat(*v as usize))
        .collect::<String>()]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect();
    let extra: Vec<String> = vec![counts
        .iter()
        .filter(|(_, v)| **v < 0)
        .map(|(c, v)| c.to_string().repeat((-*v) as usize))
        .collect::<String>()]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect();
    (score, missed, extra)
}

/// Keyword coverage score. Returns (score, hit, missing).
///
/// Strict by design (a learning tool must not silently auto-correct):
/// - space-separated languages require an exact token-sequence match —
///   saying "member" never counts as hitting "membership";
/// - CJK keywords use substring matching (no spaces to tokenize).
pub fn keyword_coverage(keywords: &[String], heard: &str) -> (u32, Vec<String>, Vec<String>) {
    if keywords.is_empty() {
        return (100, vec![], vec![]);
    }
    let heard_tokens = normalize(heard);
    let heard_lower = heard.to_lowercase();
    let is_cjk = |s: &str| {
        s.chars().any(|c| {
            ('\u{3040}'..='\u{30ff}').contains(&c) || ('\u{4e00}'..='\u{9fff}').contains(&c)
        })
    };
    let mut hit = Vec::new();
    let mut missing = Vec::new();
    for kw in keywords {
        let kw_tokens = normalize(kw);
        let found = if kw_tokens.is_empty() {
            false
        } else if is_cjk(kw) || heard_tokens.len() <= 1 {
            heard_lower.contains(&kw.to_lowercase())
                || heard_tokens.join(" ").contains(&kw_tokens.join(" "))
        } else {
            heard_tokens
                .windows(kw_tokens.len())
                .any(|w| w == kw_tokens.as_slice())
        };
        if found {
            hit.push(kw.clone());
        } else {
            missing.push(kw.clone());
        }
    }
    let score = (hit.len() as f64 / keywords.len() as f64 * 100.0).round() as u32;
    (score, hit, missing)
}

/// Character-level edit distance.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push(
                (prev[j] + usize::from(ca != cb))
                    .min(prev[j + 1] + 1)
                    .min(cur[j] + 1),
            );
        }
        prev = cur;
    }
    prev[b.len()]
}

/// For each missing keyword, find what the learner actually said that is
/// *close but not the same* (e.g. "plunge" instead of "plunged"). These are
/// the most valuable errors to surface — never count them as hits.
pub fn near_misses(missing: &[String], heard: &str) -> Vec<(String, String)> {
    let heard_tokens = normalize(heard);
    let mut out = Vec::new();
    for kw in missing {
        for tok in normalize(kw) {
            if tok.chars().count() < 4 {
                continue;
            }
            for h in &heard_tokens {
                if h.chars().count() < 4 {
                    continue;
                }
                let shared_prefix = tok.chars().zip(h.chars()).take_while(|(a, b)| a == b).count();
                let close = shared_prefix >= 4
                    || (edit_distance(&tok, h) <= 2
                        && tok.chars().count() <= h.chars().count() + 2);
                if close && !out.iter().any(|(k, _): &(String, String)| k == kw) {
                    out.push((kw.clone(), h.clone()));
                    break;
                }
            }
        }
    }
    out.truncate(8);
    out
}

/// Look up an item's reference material. `material` is a path relative to the
/// serve root, e.g. "news-practice/2026-10-31-BV..." or "book-shadowing/<slug>";
/// a "ja/" prefix maps to the 日本語 directory.
fn resolve_item(cfg: &Config, material: &str, item_id: &str) -> Result<Item> {
    let dir = if let Some(rest) = material.strip_prefix("ja/") {
        cfg.serve_root()
            .parent()
            .unwrap_or(&cfg.serve_root())
            .join("日本語")
            .join(rest)
    } else {
        cfg.serve_root().join(material)
    };
    // News practice / book chapter practice: items.json
    let items_path = dir.join("items.json");
    if items_path.exists() {
        let v: Value = serde_json::from_str(&fs::read_to_string(&items_path)?)?;
        let items: Vec<Item> = serde_json::from_value(v["items"].clone())?;
        if let Some(it) = items.into_iter().find(|i| i.id == item_id) {
            return Ok(it);
        }
        // Fall through: book shadowing chunk ids live in book.json.
    }
    // Book shadowing: book.json, item id = chunk id
    let book_path = dir.join("book.json");
    if book_path.exists() {
        let v: Value = serde_json::from_str(&fs::read_to_string(&book_path)?)?;
        for ch in v["chapters"].as_array().unwrap_or(&vec![]) {
            for chunk in ch["chunks"].as_array().unwrap_or(&vec![]) {
                if chunk["id"].as_str() == Some(item_id) {
                    let text = chunk["text"].as_str().unwrap_or("").to_string();
                    return Ok(Item {
                        id: item_id.to_string(),
                        topic: 0,
                        topic_title: ch["title"].as_str().unwrap_or("").to_string(),
                        exercise: "shadowing".into(),
                        prompt: text.clone(),
                        tts_text: text.clone(),
                        reference: text,
                        keywords: vec![],
                        clip: String::new(),
                        ..Default::default()
                    });
                }
            }
        }
        return Err(anyhow!("chunk `{item_id}` not found in {material}"));
    }
    Err(anyhow!("material `{material}` not found"))
}

/// Score a recorded answer: save audio, transcribe with whisper, compare
/// against the reference, ask the LLM for feedback on open questions.
/// `question` overrides the item prompt (discussion round-2 follow-up).
pub fn score_answer(
    cfg: &Config,
    user: &str,
    material: &str,
    item_id: &str,
    audio: &[u8],
    ext: &str,
    question: Option<&str>,
) -> Result<Value> {
    let mut item = resolve_item(cfg, material, item_id)?;
    if let Some(q) = question.filter(|q| !q.trim().is_empty()) {
        item.prompt = q.to_string();
    }
    let dir = users::recordings_dir(cfg, user)?;
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let safe_item: String = item_id
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    let filename = format!("{ts}-{safe_item}.{ext}");
    let path: PathBuf = dir.join(&filename);
    fs::write(&path, audio)?;

    let omlx = Omlx::new(cfg)?;
    let segments = omlx
        .transcribe(&path)
        .context("whisper transcription failed")?;
    let transcript = segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");

    let is_ja = crate::book::detect_lang(&item.reference) == "ja";
    let mut alignment_json: Option<serde_json::Value> = None;
    let (score, mut extra_fields, mut feedback) = match item.exercise.as_str() {
        "retell" | "discussion" | "gist" | "bullets" | "vocab" | "grammar" => {
            let (score, hit, missing) = keyword_coverage(&item.keywords, &transcript);
            let feedback = llm_feedback(&omlx, &item, &transcript).unwrap_or_default();
            let mut extra = json!({"keywords_hit": hit, "keywords_missing": missing});
            // Surface "close but wrong" forms instead of silently forgiving them.
            let near = near_misses(&missing, &transcript);
            if !near.is_empty() {
                extra["near_misses"] = json!(near
                    .iter()
                    .map(|(k, h)| format!("{k} → 你说: {h}"))
                    .collect::<Vec<_>>());
            }
            if item.exercise == "retell" && !item.targets.is_empty() {
                extra["targets_unused"] = extra["keywords_missing"].clone();
            }
            (score, extra, feedback)
        }
        _ if is_ja => {
            let (score, missed, extra) = char_diff(&item.reference, &transcript);
            (score, json!({"missed": missed, "extra": extra}), String::new())
        }
        _ => {
            let (score, alignment) = align_words(&item.reference, &transcript);
            let wrong = wrong_words(&alignment);
            alignment_json = Some(json!(alignment));
            let feedback = if score < 100 {
                coach_feedback(&omlx, &item.reference, &transcript, &wrong)
                    .unwrap_or_default()
            } else {
                "完美！发音和文本完全一致。".to_string()
            };
            (
                score,
                json!({"alignment": alignment, "wrong_words": wrong}),
                feedback,
            )
        }
    };

    // Fluency: compare speaking pace with the original audio (shadowing only).
    if item.ref_duration > 0.0
        && let Some(user_dur) = audio_duration(&path)
        && user_dur > 0.5
    {
        let ref_words = normalize(&item.reference).len() as f64;
        let heard_words = normalize(&transcript).len() as f64;
        let ref_wpm = ref_words / item.ref_duration * 60.0;
        let user_wpm = heard_words / user_dur * 60.0;
        extra_fields["pace"] = json!({
            "user_wpm": user_wpm.round(),
            "ref_wpm": ref_wpm.round(),
        });
        let pace_note = if user_wpm < ref_wpm * 0.65 {
            format!("语速偏慢（你约 {:.0} 词/分，原音约 {:.0} 词/分），下次争取连贯不停顿。", user_wpm, ref_wpm)
        } else if user_wpm > ref_wpm * 1.5 {
            format!("语速偏快（你约 {:.0} 词/分，原音约 {:.0} 词/分），注意节奏和停顿。", user_wpm, ref_wpm)
        } else {
            format!("语速不错（你约 {:.0} 词/分，原音约 {:.0} 词/分）。", user_wpm, ref_wpm)
        };
        feedback = if feedback.is_empty() {
            pace_note
        } else {
            format!("{feedback}\n{pace_note}")
        };
    }

    // ASR confidence: whisper may return avg_logprob per segment.
    let logprobs: Vec<f64> = segments
        .iter()
        .filter_map(|s| s.avg_logprob)
        .collect();
    let mut note = String::new();
    if !logprobs.is_empty() {
        let mean: f64 = logprobs.iter().sum::<f64>() / logprobs.len() as f64;
        let conf = mean.exp();
        if conf < 0.5 {
            note = "⚠️ 录音不太清晰，识别置信度低，建议靠近麦克风重录一次。".to_string();
        } else if score >= 90 && conf < 0.78 {
            // Whisper tends to "hear what was meant": a fluent-looking
            // transcript can hide pronunciation errors.
            note = "⚠️ whisper 可能把你的发音自动纠正成了正确单词（识别置信度中等）——高分不代表发音准，建议回放录音自查易错词。".to_string();
        }
    }
    if !note.is_empty() {
        extra_fields["note"] = json!(note);
    }
    if feedback.is_empty() && score == 100 {
        feedback = "很好，全部正确！".to_string();
    }

    users::append(
        cfg,
        user,
        &users::Event {
            ts: users::now_ts(),
            material: material.to_string(),
            item: item_id.to_string(),
            event: "answer".into(),
            score: Some(score),
            transcript: Some(transcript.clone()),
            feedback: if feedback.is_empty() {
                None
            } else {
                Some(feedback.clone())
            },
            recording: Some(filename.clone()),
            alignment: alignment_json,
        },
    )?;

    let recording_url = format!("/recordings/{}/{}", users::dir_name(user), filename);
    let mut result = json!({
        "score": score,
        "transcript": transcript,
        "feedback": feedback,
        "exercise": item.exercise,
        "recording_url": recording_url,
    });
    if let (Some(a), Some(b)) = (result.as_object_mut(), extra_fields.as_object()) {
        for (k, v) in b {
            a.insert(k.clone(), v.clone());
        }
    }
    Ok(result)
}

/// First `n` bytes of `s`, rounded back to a char boundary (CJK-safe).
fn truncate(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let mut end = n;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Discussion round 2: one short follow-up question that references what the
/// learner actually said and pushes deeper, grounded in the topic text.
pub fn discuss_followup(
    cfg: &Config,
    material: &str,
    item_id: &str,
    question: &str,
    transcript: &str,
) -> Result<String> {
    let item = resolve_item(cfg, material, item_id)?;
    let omlx = Omlx::new(cfg)?;
    let system = "You are a Socratic discussion partner for an English learner. /no_think";
    let user = format!(
        "Topic: {}\n\nTopic reference (news content):\n{}\n\n\
        The learner was asked: {}\n\nThe learner answered (speech transcript):\n{}\n\n\
        Ask ONE short follow-up question in English that:\n\
        - references something specific the learner said\n\
        - pushes one level deeper (ask why/how/for an example, or challenge a weak claim)\n\
        - stays strictly on this topic\n\
        Output only the question, nothing else.",
        item.topic_title,
        truncate(&item.reference, 1800),
        if question.is_empty() { &item.prompt } else { question },
        truncate(transcript, 1200)
    );
    let q = omlx.chat(system, &user)?;
    let q = q
        .trim()
        .trim_matches('"')
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if q.len() < 10 || !q.ends_with('?') {
        return Err(anyhow!("bad follow-up from LLM: {q}"));
    }
    Ok(q)
}

/// Duration of an audio file in seconds via ffprobe (None when unavailable).
fn audio_duration(path: &Path) -> Option<f64> {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "quiet", "-show_entries", "format=duration", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Chinese pronunciation coaching for wrong words (concise, actionable).
fn coach_feedback(omlx: &Omlx, reference: &str, transcript: &str, wrong: &[String]) -> Result<String> {
    if wrong.is_empty() {
        return Ok(String::new());
    }
    let system = "你是英语口语教练，给中文母语的学习者做发音纠正。点评用中文，简短具体，不超过 150 字。直接给内容，不要寒暄。\n\
        铁律：绝不替学习者脑补或自动纠正——转写文本没出现的词就是没说对；不要把“大概听懂了”当作说对了；发现可疑之处必须指出，宁可严格不可宽容。";
    let user = format!(
        "跟读练习。\n原文：{}\n学习者说：{}\n读错/漏读的词：{}\n\n\
        请给出：\n1) 每个问题词一行：单词 → 音标 + 中文发音要领（口型/重音/易混音，对照学习者实际读成了什么）\n\
        2) 一条连读或语调建议（结合原句）\n3) 一句鼓励。",
        truncate(reference, 500),
        truncate(transcript, 500),
        wrong.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
    );
    omlx.chat(system, &user)
}

/// Structured coaching for open-output exercises (gist/bullets/retell/
/// discussion/vocab): content coverage, target-language use, corrections,
/// and one model sentence.
fn llm_feedback(omlx: &Omlx, item: &Item, transcript: &str) -> Result<String> {
    let kind = match item.exercise.as_str() {
        "gist" => "一句话新闻总结",
        "bullets" => "要点复述（bullet points）",
        "retell" => "整段故事复述",
        "discussion" => "口头讨论",
        "vocab" => "目标词造句",
        "grammar" => "句型造句",
        _ => "口语练习",
    };
    let targets = if item.targets.is_empty() {
        String::new()
    } else {
        format!(
            "\n希望学习者用上的目标语言：{}",
            item.targets.join(", ")
        )
    };
    let system = "你是英语口语教练，给中文母语的学习者做点评。用中文，简洁具体，不超过 180 字。直接给内容，不要寒暄。 /no_think\n\
        铁律：绝不替学习者脑补或自动纠正——转写里没说的要点就是没覆盖，没用上的目标语言就是没用上，不得因为“大概理解了他的意思”而放过；发现错误必须明确指出，宁可严格不可宽容。\n\
        注意：转写由语音识别产生，可能已把发音错误自动写成了正确单词，不要因为转写文本看起来正确就表扬发音/用词准确。";
    let user = format!(
        "练习类型：{kind}\n任务要求：{}\n\n话题原文参考：\n{}\n{}\n\n学生口语转写：\n{}\n\n\
        请输出四段：\n\
        1. 内容：要点覆盖如何（对照原文，1-2 句）\n\
        2. 语言：目标语言/好词好句用上了哪些，漏了哪些关键的（1-2 句）\n\
        3. 纠错：最多 3 条语法或用词问题，每条格式「❌ 错 → ✅ 改」\n\
        4. 示范：一句更地道的相关英文表达",
        item.prompt,
        truncate(&item.reference, 2000),
        targets,
        truncate(transcript, 1500)
    );
    omlx.chat(system, &user)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_punctuation() {
        assert_eq!(
            normalize("Hello, World! It's 2026."),
            vec!["hello", "world", "it's", "2026"]
        );
    }

    #[test]
    fn align_perfect() {
        let (score, aligned) = align_words("the quick brown fox", "The quick brown fox!");
        assert_eq!(score, 100);
        assert!(aligned.iter().all(|a| a.op == "match"));
    }

    #[test]
    fn align_sub_and_miss() {
        let (score, aligned) = align_words("the quick brown fox jumps", "the slow fox");
        let ops: Vec<&str> = aligned.iter().map(|a| a.op).collect();
        assert_eq!(ops, vec!["match", "sub", "miss", "match", "miss"]);
        let sub = aligned.iter().find(|a| a.op == "sub").unwrap();
        assert_eq!(sub.r.as_deref(), Some("quick"));
        assert_eq!(sub.h.as_deref(), Some("slow"));
        assert_eq!(score, 50); // 1 - (2 miss + 0.5 sub)/5 = 0.5
    }

    #[test]
    fn align_extra_free() {
        let (score, aligned) = align_words("hello world", "hello beautiful world");
        assert_eq!(score, 100);
        assert_eq!(aligned.iter().filter(|a| a.op == "extra").count(), 1);
    }

    #[test]
    fn truncate_is_char_boundary_safe() {
        let s = "女".repeat(1000); // 3000 bytes
        let t = truncate(&s, 2000);
        assert_eq!(t.chars().count(), 666);
        assert!(t.len() <= 2000);
        assert_eq!(truncate("abc", 10), "abc");
    }

    #[test]
    fn coverage_counts_hits() {
        let kws = vec!["critical minerals".to_string(), "sovereignty".to_string()];
        let (score, hit, missing) = keyword_coverage(&kws, "Canada wants Critical Minerals and trade");
        assert_eq!(score, 50);
        assert_eq!(hit, vec!["critical minerals"]);
        assert_eq!(missing, vec!["sovereignty"]);
    }

    #[test]
    fn coverage_is_strict_no_stem_forgiveness() {
        // Saying "member" must NOT silently count as hitting "membership".
        let kws = vec!["membership".to_string()];
        let (_, hit, missing) = keyword_coverage(&kws, "Canada wants associate member status");
        assert!(hit.is_empty());
        assert_eq!(missing, vec!["membership"]);
        // Exact word still hits.
        let (_, hit, _) = keyword_coverage(&kws, "Canada wants associate membership");
        assert_eq!(hit, vec!["membership"]);
    }

    #[test]
    fn coverage_japanese_substring() {
        let kws = vec!["銭湯".to_string(), "追跡する".to_string()];
        let (_, hit, missing) = keyword_coverage(&kws, "夜の銭湯で男を追跡しました");
        assert_eq!(hit, vec!["銭湯"]);
        assert_eq!(missing, vec!["追跡する"]);
    }

    #[test]
    fn near_miss_flags_close_forms() {
        // "plunge" instead of "plunged", "member" instead of "membership":
        // surfaced for the learner, never counted as correct.
        let miss = near_misses(
            &["plunged".to_string(), "membership".to_string(), "unrelated".to_string()],
            "tech stocks plunge after the associate member announcement",
        );
        assert!(miss.contains(&("plunged".to_string(), "plunge".to_string())));
        assert!(miss.contains(&("membership".to_string(), "member".to_string())));
        assert!(!miss.iter().any(|(k, _)| k == "unrelated"));
    }
}
