use crate::config::Config;
use crate::cut::slugify;
use crate::omlx::Omlx;
use crate::practice;
use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

const MIN_CHUNK_WORDS: usize = 15;
const MAX_CHUNK_WORDS: usize = 40;

/// Keep the Japanese TTS literal: no added fillers, interjections or reactions.
pub const JA_TTS_INSTRUCT: &str =
    "Read the Japanese text exactly as written, in a clear, calm, standard tone. \
     Do not add any words, fillers, interjections, reactions or trailing particles.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chunk {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chapter {
    pub title: String,
    pub chunks: Vec<Chunk>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Book {
    pub title: String,
    pub slug: String,
    /// "en" | "ja"
    #[serde(default = "default_lang")]
    pub lang: String,
    pub chapters: Vec<Chapter>,
}

fn default_lang() -> String {
    "en".to_string()
}

/// "ja" when kana make up a significant share of the letters.
pub fn detect_lang(text: &str) -> &'static str {
    let sample: String = text.chars().take(2000).collect();
    let letters = sample.chars().filter(|c| c.is_alphabetic()).count();
    let kana = sample
        .chars()
        .filter(|c| ('\u{3040}'..='\u{30ff}').contains(c))
        .count();
    if letters > 0 && kana * 10 > letters {
        "ja"
    } else {
        "en"
    }
}

/// Directory for a language's books: english → english/book-shadowing,
/// japanese → 日本語/book-shadowing.
pub fn dir_for(cfg: &Config, lang: &str) -> PathBuf {
    if lang == "ja" {
        cfg.serve_root()
            .parent()
            .unwrap_or(&cfg.serve_root())
            .join("日本語")
            .join("book-shadowing")
    } else {
        cfg.book_dir()
    }
}

/// URL material id used by the web app / APIs.
pub fn material_for(lang: &str, slug: &str) -> String {
    if lang == "ja" {
        format!("ja/book-shadowing/{slug}")
    } else {
        format!("book-shadowing/{slug}")
    }
}

fn book_path(cfg: &Config, slug: &str) -> PathBuf {
    for lang in ["en", "ja"] {
        let p = dir_for(cfg, lang).join(slug).join("book.json");
        if p.exists() {
            return p;
        }
    }
    cfg.book_dir().join(slug).join("book.json")
}

pub fn load(cfg: &Config, slug: &str) -> Result<Book> {
    let path = book_path(cfg, slug);
    let text = fs::read_to_string(&path)
        .with_context(|| format!("reading {} — run `news-drill book import` first", path.display()))?;
    Ok(serde_json::from_str(&text)?)
}

/// Import a txt/md/epub file, split into shadowing chunks, write book.json +
/// book.html. Language (en/ja) is auto-detected. Returns (slug, lang).
pub fn import(cfg: &Config, file: &Path, title: Option<&str>) -> Result<(String, String)> {
    let ext = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let (default_title, chapters) = match ext.as_str() {
        "epub" => parse_epub(file)?,
        _ => {
            let text = fs::read_to_string(file)
                .with_context(|| format!("reading {}", file.display()))?;
            let name = file
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("book")
                .to_string();
            (name, parse_plain(&text))
        }
    };
    let sample: String = chapters
        .iter()
        .map(|(_, t)| t.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let lang = detect_lang(&sample).to_string();
    let title = title.unwrap_or(&default_title).to_string();
    let slug = {
        let s = slugify(&title);
        if s == "topic" {
            // Non-ASCII title (e.g. all Japanese) leaves an empty slug.
            use sha1::Digest;
            let h: String = sha1::Sha1::digest(&title)
                .iter()
                .take(4)
                .map(|b| format!("{b:02x}"))
                .collect();
            format!("book-{h}")
        } else {
            s
        }
    };
    let dir = dir_for(cfg, &lang).join(&slug);
    fs::create_dir_all(&dir)?;

    let chapters: Vec<Chapter> = chapters
        .into_iter()
        .map(|(ch_title, text)| {
            let chunks = if lang == "ja" {
                chunk_sentences_ja(&split_sentences_ja(&text))
            } else {
                chunk_sentences(&split_sentences(&text))
            };
            let chunks = chunks
                .into_iter()
                .enumerate()
                .map(|(i, text)| Chunk {
                    id: format!("{}-{}", slugify(&ch_title).replace('-', ""), i + 1),
                    text,
                    audio: None,
                })
                .collect();
            Chapter {
                title: ch_title,
                chunks,
            }
        })
        .filter(|c| !c.chunks.is_empty())
        .collect();
    // Ensure chunk ids are unique across chapters.
    let mut chapters: Vec<Chapter> = chapters;
    let mut seen = std::collections::HashSet::new();
    for (ci, ch) in chapters.iter_mut().enumerate() {
        for chunk in &mut ch.chunks {
            if !seen.insert(chunk.id.clone()) {
                chunk.id = format!("c{}-{}", ci + 1, chunk.id);
                seen.insert(chunk.id.clone());
            }
        }
    }
    let total: usize = chapters.iter().map(|c| c.chunks.len()).sum();
    let book = Book {
        title: title.clone(),
        slug: slug.clone(),
        lang: lang.clone(),
        chapters,
    };
    fs::write(
        dir_for(cfg, &lang).join(&slug).join("book.json"),
        serde_json::to_string_pretty(&book)?,
    )?;
    write_page(cfg, &book)?;
    println!(
        "imported `{}` ({}, {}): {} chapters, {} chunks → {}",
        title,
        ext,
        lang,
        book.chapters.len(),
        total,
        dir.display()
    );
    println!("next: news-drill book tts {slug} --chapter 1 && news-drill book enrich {slug}");
    Ok((slug, lang))
}

/// Generate TTS audio for chunks (default: chapter 1 only).
pub fn tts(cfg: &Config, slug: &str, chapter: Option<usize>, all: bool) -> Result<()> {
    let mut book = load(cfg, slug)?;
    let omlx = Omlx::new(cfg)?;
    omlx.check()?;
    let (voice, instruct) = if book.lang == "ja" {
        (cfg.tts_voice_ja.as_str(), Some(JA_TTS_INSTRUCT))
    } else {
        (
            cfg.tts_voice.as_str(),
            if cfg.tts_instruct.is_empty() {
                None
            } else {
                Some(cfg.tts_instruct.as_str())
            },
        )
    };
    let dir = dir_for(cfg, &book.lang).join(slug);
    let mut done = 0;
    for (ci, ch) in book.chapters.iter_mut().enumerate() {
        let want = all || chapter == Some(ci + 1) || (chapter.is_none() && ci == 0);
        if !want {
            continue;
        }
        let audio_dir = dir.join("audio").join(format!("{:02}", ci + 1));
        fs::create_dir_all(&audio_dir)?;
        for (ni, chunk) in ch.chunks.iter_mut().enumerate() {
            let rel = format!("audio/{:02}/{:03}.mp3", ci + 1, ni + 1);
            let path = dir.join(&rel);
            // Skip only when the file is actually there (book.json may point
            // at audio that has since been deleted).
            if chunk.audio.is_some() && path.exists() {
                continue;
            }
            if !path.exists() {
                // TTS reads the original text (its own g2p handles kanji);
                // hiragana input makes it hallucinate fillers/interjections.
                let mp3 = omlx
                    .speech(&chunk.text, voice, instruct)
                    .with_context(|| format!("TTS failed for chunk {}", chunk.id))?;
                fs::write(&path, &mp3)?;
            }
            chunk.audio = Some(rel);
            done += 1;
            if done % 10 == 0 {
                println!("  {done} chunks synthesized...");
            }
        }
        println!("chapter {} done ({} chunks)", ci + 1, ch.chunks.len());
    }
    fs::write(
        dir_for(cfg, &book.lang).join(slug).join("book.json"),
        serde_json::to_string_pretty(&book)?,
    )?;
    write_page(cfg, &book)?;
    println!("book page updated: {}", dir.join("book.html").display());
    Ok(())
}

const PAGE_SIZE: usize = 20;

// ---------- chapter practice (vocab / grammar / story retell) ----------

/// A grammar/sentence-pattern point worth drilling, from the chapter text.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GrammarPoint {
    pub pattern: String,
    pub zh: String,
    #[serde(default)]
    pub example: String,
    /// Surface forms that count as "used" when scoring (e.g. ["てしまう","ちゃう"]).
    #[serde(default)]
    pub forms: Vec<String>,
}

/// Per-chapter practice material, LLM-generated and cached in enrich.json.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChapterEnrich {
    #[serde(default)]
    pub vocab: Vec<crate::enrich::Vocab>,
    #[serde(default)]
    pub grammar: Vec<GrammarPoint>,
    /// Story summary in the book's language (retell outline).
    #[serde(default)]
    pub summary: String,
    /// Target words to weave into the retell.
    #[serde(default)]
    pub keywords: Vec<String>,
}

fn enrich_path(cfg: &Config, book: &Book) -> PathBuf {
    dir_for(cfg, &book.lang).join(&book.slug).join("enrich.json")
}

/// Load cached chapter enrichment (None when not generated yet).
pub fn load_enrich(cfg: &Config, book: &Book) -> Option<Vec<ChapterEnrich>> {
    let text = fs::read_to_string(enrich_path(cfg, book)).ok()?;
    let v: Vec<ChapterEnrich> = serde_json::from_str(&text).ok()?;
    if v.len() == book.chapters.len() {
        Some(v)
    } else {
        None
    }
}

impl ChapterEnrich {
    fn is_empty(&self) -> bool {
        self.vocab.is_empty() && self.grammar.is_empty() && self.summary.is_empty()
    }
}

/// Generate (or load) per-chapter practice material, write items.json, and
/// refresh book.html. Chapters with a non-empty cached entry are kept, so
/// re-running only fills chapters that previously failed; --force
/// regenerates everything.
pub fn enrich(cfg: &Config, slug: &str, force: bool) -> Result<()> {
    let book = load(cfg, slug)?;
    let cached = load_enrich(cfg, &book).unwrap_or_default();
    if !force
        && cached.len() == book.chapters.len()
        && cached.iter().all(|e| !e.is_empty())
    {
        write_items(cfg, &book, &cached)?;
        write_page(cfg, &book)?;
        println!("enrich cached: {} chapters", cached.len());
        return Ok(());
    }
    let omlx = Omlx::new(cfg)?;
    omlx.check()?;
    let mut out: Vec<ChapterEnrich> = Vec::with_capacity(book.chapters.len());
    for (ci, ch) in book.chapters.iter().enumerate() {
        if !force && cached.get(ci).is_some_and(|e| !e.is_empty()) {
            out.push(cached[ci].clone());
            continue;
        }
        let text = chapter_text(ch);
        match enrich_chapter(&omlx, &book.lang, &ch.title, &text) {
            Ok(mut e) => {
                sanitize_chapter(&mut e, &text);
                println!(
                    "enrich ch{}: {} vocab, {} grammar",
                    ci + 1,
                    e.vocab.len(),
                    e.grammar.len()
                );
                out.push(e);
            }
            Err(e) => {
                eprintln!("enrich ch{} failed: {e:#}", ci + 1);
                out.push(cached.get(ci).cloned().unwrap_or_default());
            }
        }
    }
    fs::write(enrich_path(cfg, &book), serde_json::to_string_pretty(&out)?)?;
    write_items(cfg, &book, &out)?;
    write_page(cfg, &book)?;
    println!("enrich written: {}", enrich_path(cfg, &book).display());
    Ok(())
}

fn chapter_text(ch: &Chapter) -> String {
    ch.chunks
        .iter()
        .map(|c| c.text.as_str())
        .collect::<Vec<_>>()
        .join(if detect_lang(ch.chunks.first().map(|c| c.text.as_str()).unwrap_or("")) == "ja" {
            ""
        } else {
            " "
        })
}

fn enrich_chapter(omlx: &Omlx, lang: &str, title: &str, text: &str) -> Result<ChapterEnrich> {
    let truncated: String = text.chars().take(6000).collect();
    let system = "You design chapter practice for a language learner. Output only valid JSON. /no_think";
    let user = if lang == "ja" {
        format!(
            "章节：{title}\n\n日文原文：\n{truncated}\n\n\
            为中文母语的日语学习者提取本章练习材料（词汇语法必须出自原文）：\n\
            - vocab: 4-6 个值得主动掌握的高级词汇或惯用表达。每个：word（原文中的形式）, pos（词性）, zh（中文释义）, example（新造短句）\n\
            - grammar: 2-4 个本章出现的语法句型（如 〜てしまう、〜わけではない）。每个：pattern（句型）, zh（中文说明）, example（新造短句）, forms（判定“用到了”的表面形式数组，如 [\"てしまう\",\"ちゃう\"]）\n\
            - summary: 本章故事梗概（日文，2-3 句，复述练习的参考提纲）\n\
            - keywords: 复述时应尽量用上的 4-6 个日文词/表达\n\
            只输出 JSON 对象：{{\"vocab\":[...],\"grammar\":[...],\"summary\":\"...\",\"keywords\":[...]}}"
        )
    } else {
        format!(
            "Chapter: {title}\n\nText:\n{truncated}\n\n\
            Extract practice material for an advanced English learner (must come from the text):\n\
            - vocab: 4-6 sophisticated words or expressions worth actively using. Each: word (exact form in the text), pos, zh (concise Chinese gloss), example (a NEW short sentence)\n\
            - grammar: 2-4 grammar patterns used in the text worth practicing (e.g. inversion, cleft sentence, participle clause, subjunctive). Each: pattern (name/structure), zh (concise Chinese explanation), example (a NEW short sentence), forms (surface strings that count as \"used\", e.g. [\"not only did\"])\n\
            - summary: a 2-3 sentence summary of the chapter's story (retell outline)\n\
            - keywords: 4-6 words/expressions from the text the learner should reuse when retelling\n\
            Output ONLY a JSON object: {{\"vocab\":[...],\"grammar\":[...],\"summary\":\"...\",\"keywords\":[...]}}"
        )
    };
    let mut last_err = anyhow!("no attempt");
    for attempt in 0..2 {
        let prompt = if attempt == 0 {
            user.clone()
        } else {
            format!("{user}\n\nIMPORTANT: output ONLY the raw JSON object, nothing else.")
        };
        let resp = omlx.chat(system, &prompt)?;
        match parse_chapter_enrich(&resp) {
            Ok(e) => return Ok(e),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn parse_chapter_enrich(resp: &str) -> Result<ChapterEnrich> {
    let start = resp.find('{').ok_or_else(|| anyhow!("no JSON object"))?;
    let end = resp.rfind('}').ok_or_else(|| anyhow!("no JSON object"))?;
    serde_json::from_str(&resp[start..=end]).context("parsing chapter enrich JSON")
}

/// Drop hallucinated entries and cap sizes.
fn sanitize_chapter(e: &mut ChapterEnrich, text: &str) {
    let lower = text.to_lowercase();
    let contains = |needle: &str| lower.contains(&needle.to_lowercase());
    e.vocab.retain(|v| !v.word.is_empty() && contains(&v.word));
    e.grammar.retain(|g| {
        !g.pattern.is_empty() && (g.forms.is_empty() || g.forms.iter().any(|f| contains(f)))
    });
    for g in &mut e.grammar {
        if g.forms.is_empty() {
            g.forms.push(g.pattern.clone());
        }
    }
    e.vocab.truncate(6);
    e.grammar.truncate(4);
    e.keywords.truncate(6);
    e.summary = e.summary.trim().to_string();
}

/// items.json for the book's speaking exercises (chunk shadowing ids still
/// resolve via book.json).
fn write_items(cfg: &Config, book: &Book, enr: &[ChapterEnrich]) -> Result<()> {
    let material = material_for(&book.lang, &book.slug);
    let mut items = Vec::new();
    for (ci, ch) in book.chapters.iter().enumerate() {
        let cn = ci + 1;
        let e = enr.get(ci).cloned().unwrap_or_default();
        let text = chapter_text(ch);
        let mk = |suffix: &str, exercise: &str| practice::Item {
            id: format!("ch{cn}-{suffix}"),
            topic: cn,
            topic_title: ch.title.clone(),
            exercise: exercise.into(),
            reference: text.clone(),
            ..Default::default()
        };
        for (k, v) in e.vocab.iter().take(4).enumerate() {
            let mut it = mk(&format!("vocab-{k}"), "vocab");
            it.prompt = if book.lang == "ja" {
                format!("「{}」を使って、この章の物語について文を作ってください。", v.word)
            } else {
                format!(
                    "Use the word \"{}\" in a sentence about this chapter's story.",
                    v.word
                )
            };
            it.tts_text = if book.lang == "ja" {
                format!("「{}」を使って、この章の内容について一文作ってください。", v.word)
            } else {
                format!("Use the word {} in a sentence about the story.", v.word)
            };
            it.keywords = vec![v.word.clone()];
            items.push(it);
        }
        for (k, g) in e.grammar.iter().enumerate() {
            let mut it = mk(&format!("grammar-{k}"), "grammar");
            it.prompt = if book.lang == "ja" {
                format!("「{}」の形で文を作ってください。", g.pattern)
            } else {
                format!("Make a sentence using the pattern \"{}\".", g.pattern)
            };
            it.tts_text = if book.lang == "ja" {
                format!("「{}」の形で一文作ってください。", g.pattern)
            } else {
                format!("Make a sentence using this pattern: {}.", g.pattern)
            };
            it.keywords = g.forms.clone();
            items.push(it);
        }
        if !e.summary.is_empty() {
            let mut it = mk("retell", "retell");
            it.prompt = e.summary.clone();
            it.tts_text = if book.lang == "ja" {
                "この章の物語を、自分の言葉で話してください。".to_string()
            } else {
                "Now retell this chapter's story in your own words.".to_string()
            };
            it.keywords = e.keywords.clone();
            it.targets = e.keywords.clone();
            items.push(it);
        }
    }
    let dir = dir_for(cfg, &book.lang).join(&book.slug);
    fs::write(
        dir.join("items.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "material": material,
            "title": book.title,
            "items": items,
        }))?,
    )?;
    Ok(())
}

/// Shadowing page: sticky chapter tabs (one chapter at a time), per-chunk
/// audio + revealable text + record button, 20 chunks per page.
fn write_page(cfg: &Config, book: &Book) -> Result<()> {
    let dir = dir_for(cfg, &book.lang).join(&book.slug);
    let material = material_for(&book.lang, &book.slug);
    let enriches = load_enrich(cfg, book).unwrap_or_default();
    let total: usize = book.chapters.iter().map(|c| c.chunks.len()).sum();
    let mut h = format!(
        "<!DOCTYPE html><html lang=en><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>{}</title><style>{}</style></head><body>\
         <h1>📖 {}</h1><p class=meta>原著跟读 · {} chapters · {} 段 · <a href=\"/\">← 首页</a></p>{}{}\
         <p><a id=continue class=ghost style=\"display:none\" href=\"#\">继续上次 →</a></p>\
         <div class=tabs>",
        esc(&book.title),
        practice::APP_CSS,
        esc(&book.title),
        book.chapters.len(),
        total,
        practice::speedbar_html(),
        if book.lang == "ja" {
            " <button class=ghost id=furiToggle>显示注音</button>"
        } else {
            ""
        }
    );
    for (ci, ch) in book.chapters.iter().enumerate() {
        let label: String = {
            let t: String = ch.title.chars().take(12).collect();
            if ch.title.chars().count() > 12 {
                format!("{t}…")
            } else {
                t
            }
        };
        h += &format!(
            "<button class=tab data-ch=\"{}\" onclick=\"showCh({})\">{}</button>",
            ci + 1,
            ci + 1,
            esc(&label)
        );
    }
    h += "</div>";
    for (ci, ch) in book.chapters.iter().enumerate() {
        let playable: Vec<String> = ch
            .chunks
            .iter()
            .filter(|c| c.audio.is_some())
            .map(|c| c.id.clone())
            .collect();
        h += &format!(
            "<div class=chapter id=\"ch{0}\" data-ch=\"{0}\" style=\"display:none\">\
             <div class=chhead><h2>{1} <span class=meta>({2} 段)</span></h2>",
            ci + 1,
            esc(&ch.title),
            ch.chunks.len()
        );
        if !playable.is_empty() {
            h += &format!(
                "<button class=ghost onclick='playChapter(this, {})'>▶ 连续播放本章</button>",
                serde_json::to_string(&playable)?
            );
        }
        h += "</div>";
        let hidden_count = ch.chunks.len().saturating_sub(PAGE_SIZE);
        for (ni, chunk) in ch.chunks.iter().enumerate() {
            let cls = if ni >= PAGE_SIZE { "item more" } else { "item" };
            h += &format!("<div class=\"{}\" id=\"{}\">", cls, esc(&chunk.id));
            if let Some(audio) = &chunk.audio {
                h += &format!(
                    "<div class=audiorow><audio controls preload=none src=\"{}\"></audio><button class=spd>1x</button></div>",
                    esc(audio)
                );
            }
            let text_html = if book.lang == "ja" {
                crate::furigana::annotate(&chunk.text)
            } else {
                esc(&chunk.text)
            };
            h += &format!(
                "<details><summary>显示原文</summary><p>{text_html}</p></details>"
            );
            h += &format!(
                "<button class=\"ghost anabtn\" data-item=\"{}\" type=button>🔍 单词·语法</button>\
                 <div class=result id=\"ana-{}\"></div>",
                esc(&chunk.id),
                esc(&chunk.id)
            );
            h += &practice::item_controls(&chunk.id, chunk.audio.is_some());
            h += "</div>";
        }
        if hidden_count > 0 {
            h += &format!(
                "<button class=morebtn>显示更多（还有 {hidden_count} 段）</button>"
            );
        }
        // Chapter practice: vocab / grammar / story retell (when enriched).
        if let Some(e) = enriches.get(ci)
            && (!e.vocab.is_empty() || !e.grammar.is_empty() || !e.summary.is_empty())
        {
            h += &chapter_practice_html(book, ci, ch, e);
        }
        h += "</div>";
    }
    h += &format!(
        "<script>window.__MATERIAL={};</script><script>{}</script><script>{}</script><script>{}</script><script>{}</script>{}</body></html>",
        serde_json::to_string(&material)?,
        practice::RECORDER_JS,
        PLAY_CHAPTER_JS,
        practice::MEDIA_JS,
        BOOK_PAGE_JS,
        if book.lang == "ja" {
            format!("<script>{FURI_JS}</script>")
        } else {
            String::new()
        }
    );
    fs::write(dir.join("book.html"), h)?;
    Ok(())
}

/// Per-chapter practice section: target-language panel (vocab + grammar),
/// sentence-making drills, and a story-retell exercise. Instructions are in
/// the book's language (Japanese gets furigana); Chinese appears only as
/// glosses, never as the task language.
fn chapter_practice_html(book: &Book, ci: usize, _ch: &Chapter, e: &ChapterEnrich) -> String {
    let cn = ci + 1;
    let ja = book.lang == "ja";
    // Content text in the book's language: ruby-annotated for Japanese.
    let show = |s: &str| -> String {
        if ja {
            crate::furigana::annotate(s)
        } else {
            esc(s)
        }
    };
    // TTS reads the original text (its own g2p handles kanji readings);
    // plain hiragana input makes the model hallucinate fillers/interjections.
    let say = |text: &str| -> String {
        format!(
            "<button class=saybtn data-say=\"{}\" title=\"🔊\">🔊</button>",
            esc(text)
        )
    };
    let (h_practice, h_vocab, h_grammar, ths) = if ja {
        (
            "📝 この章の練習（読み終わったらやってみよう）",
            "重要な単語",
            "文法・句型",
            ("単語", "品詞", "意味"),
        )
    } else {
        (
            "📝 Chapter Practice (do these after reading)",
            "Key Vocabulary",
            "Grammar Patterns",
            ("Word", "POS", "Meaning"),
        )
    };
    let mut h = format!("<div class=\"target bookex\"><h3>{}</h3>", show(h_practice));
    // Target-language panel.
    if !e.vocab.is_empty() {
        h += &format!(
            "<p><b>{}</b></p><table class=vtab><tr><th>{}</th><th>{}</th><th>{}</th></tr>",
            show(h_vocab), ths.0, ths.1, ths.2
        );
        for v in &e.vocab {
            h += &format!(
                "<tr><td><b>{}</b> {}<br><span class=meta>{}</span> {}</td><td>{}</td><td class=zh>{}</td></tr>",
                show(&v.word),
                say(&v.word),
                show(&v.example),
                say(&v.example),
                esc(&v.pos),
                esc(&v.zh)
            );
        }
        h += "</table>";
    }
    if !e.grammar.is_empty() {
        h += &format!("<p><b>{}</b></p>", show(h_grammar));
        for g in &e.grammar {
            h += &format!(
                "<p style=\"margin:.3em 0\"><b>{}</b> {} — <span class=zh>{}</span><br><span class=meta>{}</span> {}</p>",
                show(&g.pattern),
                say(&g.pattern),
                esc(&g.zh),
                show(&g.example),
                say(&g.example)
            );
        }
    }
    h += "</div>";
    // Sentence-making drills.
    for (k, v) in e.vocab.iter().take(4).enumerate() {
        let id = format!("ch{cn}-vocab-{k}");
        let task = if ja {
            show(&format!(
                "✏️ 「{}」を使って、この章の物語について文を作ろう",
                v.word
            ))
        } else {
            format!(
                "✏️ Use <b>{}</b> in a sentence about this chapter's story",
                esc(&v.word)
            )
        };
        h += &format!(
            "<div class=item id=\"{id}\"><p class=qtitle>{task} {} <span class=meta>({})</span></p>",
            say(&v.word),
            esc(&v.zh)
        );
        h += &practice::item_controls(&id, true);
        h += "</div>";
    }
    for (k, g) in e.grammar.iter().enumerate() {
        let id = format!("ch{cn}-grammar-{k}");
        let task = if ja {
            show(&format!("✏️ 「{}」の形で文を作ろう", g.pattern))
        } else {
            format!(
                "✏️ Make a sentence with the pattern <b>{}</b>",
                esc(&g.pattern)
            )
        };
        h += &format!(
            "<div class=item id=\"{id}\"><p class=qtitle>{task} <span class=meta>({})</span></p>",
            esc(&g.zh)
        );
        h += &practice::item_controls(&id, true);
        h += "</div>";
    }
    // Story retell.
    if !e.summary.is_empty() {
        let id = format!("ch{cn}-retell");
        let (title, instruct, outline) = if ja {
            (
                "📖 自分の言葉でこの章を話そう",
                "下の提纲を参考に、目標の言葉をできるだけ使って話してみよう：",
                "物語のあらすじ（参考）",
            )
        } else {
            (
                "📖 Retell the Chapter in Your Own Words",
                "Retell this chapter's story (outline available — try to use the target words):",
                "Story outline (reference)",
            )
        };
        h += &format!(
            "<div class=item id=\"{id}\"><h3 class=qtitle>{}</h3><p>{}</p>\
             <details><summary>{}</summary><p>{}</p></details>",
            show(title),
            show(instruct),
            esc(outline),
            show(&e.summary)
        );
        if !e.keywords.is_empty() {
            h += "<div class=chips>";
            for kw in &e.keywords {
                h += &format!(
                    "<span class=say data-say=\"{}\">{}</span>",
                    esc(kw),
                    show(kw)
                );
            }
            h += "</div>";
        }
        h += &practice::item_controls(&id, true);
        h += "</div>";
    }
    h
}

/// On-demand per-chunk language analysis (vocab + grammar), LLM-generated
/// once and cached in the book's analysis/ directory (content-derived, so
/// shared across users).
pub fn analyze(cfg: &Config, material: &str, item_id: &str) -> Result<serde_json::Value> {
    let slug = material
        .strip_prefix("ja/book-shadowing/")
        .or_else(|| material.strip_prefix("book-shadowing/"))
        .ok_or_else(|| anyhow!("bad material `{material}`"))?;
    let book = load(cfg, slug)?;
    let text = book
        .chapters
        .iter()
        .flat_map(|c| &c.chunks)
        .find(|c| c.id == item_id)
        .map(|c| c.text.clone())
        .ok_or_else(|| anyhow!("chunk `{item_id}` not found"))?;

    let dir = dir_for(cfg, &book.lang).join(slug).join("analysis");
    fs::create_dir_all(&dir)?;
    let safe: String = item_id
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    let cache = dir.join(format!("{safe}.json"));
    if let Ok(cached) = fs::read_to_string(&cache)
        && let Ok(v) = serde_json::from_str(&cached)
    {
        return Ok(v);
    }

    let omlx = Omlx::new(cfg)?;
    let truncated: String = text.chars().take(1200).collect();
    let system =
        "You analyze texts for language learners. Output only valid JSON. /no_think";
    let user = if book.lang == "ja" {
        format!(
            "分析下面这段日文（读者是中文母语的学习者）：\n\n{truncated}\n\n\
            输出：\n\
            - vocab: 3-6 个值得学的词（优先汉字词/惯用表达）。每个：word（文中形式）, reading（平假名读音）, pos（词性）, zh（中文意思）\n\
            - grammar: 1-3 个本段出现的语法句型。每个：pattern（句型）, zh（中文讲解，一句话）, example（本段中的原句）\n\
            只输出 JSON 对象：{{\"vocab\":[...],\"grammar\":[...]}}"
        )
    } else {
        format!(
            "Analyze this English text for a Chinese learner:\n\n{truncated}\n\n\
            Output:\n\
            - vocab: 3-6 words worth learning (prefer advanced/idiomatic). Each: word, reading (IPA), pos, zh (concise Chinese gloss)\n\
            - grammar: 1-3 grammar points present in the text. Each: pattern, zh (one-line Chinese explanation), example (the sentence from the text)\n\
            Output ONLY a JSON object: {{\"vocab\":[...],\"grammar\":[...]}}"
        )
    };
    let mut last_err = anyhow!("no attempt");
    for _ in 0..2 {
        let resp = omlx.chat(system, &user)?;
        let parsed = (|| -> Result<serde_json::Value> {
            let start = resp.find('{').ok_or_else(|| anyhow!("no JSON object"))?;
            let end = resp.rfind('}').ok_or_else(|| anyhow!("no JSON object"))?;
            let v: serde_json::Value = serde_json::from_str(&resp[start..=end])?;
            if !v["vocab"].is_array() || !v["grammar"].is_array() {
                return Err(anyhow!("missing vocab/grammar arrays"));
            }
            Ok(v)
        })();
        match parsed {
            Ok(v) => {
                fs::write(&cache, serde_json::to_string_pretty(&v)?).ok();
                return Ok(v);
            }
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// Furigana UI: click a ruby to reveal its reading; the header button toggles
/// all readings (persisted).
const FURI_JS: &str = r#"
document.addEventListener('click', e => {
  const r = e.target.closest('ruby');
  if(r) r.classList.toggle('show');
});
(function(){
  const btn = document.getElementById('furiToggle');
  if(!btn) return;
  const set = on => {
    document.body.classList.toggle('furi-on', on);
    btn.textContent = on ? '隐藏注音' : '显示注音';
    localStorage.setItem('nd_furi', on ? '1' : '0');
  };
  btn.onclick = () => set(!document.body.classList.contains('furi-on'));
  if(localStorage.getItem('nd_furi') === '1') set(true);
})();
"#;

/// Chapter tab switching + "show more" pagination + per-chunk analysis.
const BOOK_PAGE_JS: &str = r#"
document.addEventListener('click', async e=>{
  const btn=e.target.closest('.anabtn'); if(!btn) return;
  const id=btn.dataset.item;
  const box=document.getElementById('ana-'+id);
  if(box.style.display==='block'){ box.style.display='none'; return; }
  box.style.display='block'; box.textContent='分析中（首次约几秒，之后有缓存）...';
  try{
    const j=await(await fetch('/api/book/analyze?material='+encodeURIComponent(M)+'&item='+encodeURIComponent(id))).json();
    if(j.error){ box.textContent='分析失败: '+j.error; return; }
    let h='';
    if(j.vocab&&j.vocab.length){
      h+='<table class=vtab><tr><th>单词</th><th>读音</th><th>词性</th><th>意思</th></tr>'+
        j.vocab.map(v=>'<tr><td><b>'+escHtml(v.word||'')+'</b> <button class=saybtn data-say="'+escHtml(v.word||'')+'" title="🔊">🔊</button></td><td>'+escHtml(v.reading||'')+'</td><td>'+escHtml(v.pos||'')+'</td><td class=zh>'+escHtml(v.zh||'')+'</td></tr>').join('')+'</table>';
    }
    if(j.grammar&&j.grammar.length){
      h+='<p><b>语法</b></p>'+j.grammar.map(g=>'<p style="margin:.3em 0">・<b>'+escHtml(g.pattern||'')+'</b> — <span class=zh>'+escHtml(g.zh||'')+'</span>'+(g.example?'<br><span class=meta>'+escHtml(g.example)+'</span>':'')+'</p>').join('');
    }
    box.innerHTML=h||'这段没有可分析的重点';
  }catch(err){ box.textContent='分析失败: '+err; }
});
function showCh(n, scrollTop){  document.querySelectorAll('.chapter').forEach(c=>c.style.display='none');
  const ch = document.getElementById('ch'+n);
  if(!ch) return;
  ch.style.display = 'block';
  document.querySelectorAll('.tab').forEach(t=>t.classList.toggle('on', t.dataset.ch === String(n)));
  const tab = document.querySelector('.tab[data-ch="'+n+'"]');
  if(tab) tab.scrollIntoView({inline:'center', block:'nearest'});
  if(scrollTop !== false) window.scrollTo({top:0});
  history.replaceState(null, '', '#ch'+n);
}
document.querySelectorAll('.morebtn').forEach(b => b.onclick = () => {
  const ch = b.closest('.chapter');
  const hidden = [...ch.querySelectorAll('.item.more:not(.show)')];
  hidden.slice(0, 20).forEach(e => e.classList.add('show'));
  const left = ch.querySelectorAll('.item.more:not(.show)').length;
  if(left > 0){ b.textContent = '显示更多（还有 ' + left + ' 段）'; }
  else { b.textContent = '全部显示完毕'; b.disabled = true; }
});
(function(){
  const m = location.hash.match(/ch(\d+)/);
  showCh(m ? +m[1] : 1, false);
})();
"#;

/// Sequential chapter playback with current-chunk highlight; tap again to stop.
const PLAY_CHAPTER_JS: &str = r#"
let pq = [], pi = 0, pBtn = null, pAudio = null;
function playChapter(btn, ids){
  if(pBtn === btn && pAudio){
    pAudio.pause(); pAudio = null; btn.textContent = '▶ 连续播放本章'; pBtn = null;
    document.querySelectorAll('.item.playing').forEach(e=>e.classList.remove('playing'));
    return;
  }
  if(pAudio){ pAudio.pause(); document.querySelectorAll('.item.playing').forEach(e=>e.classList.remove('playing')); if(pBtn) pBtn.textContent = '▶ 连续播放本章'; }
  pq = ids; pi = 0; pBtn = btn; btn.textContent = '⏹ 停止播放';
  playNext();
}
function playNext(){
  if(pi >= pq.length){ if(pBtn) pBtn.textContent = '▶ 连续播放本章'; pBtn = null; pAudio = null;
    document.querySelectorAll('.item.playing').forEach(e=>e.classList.remove('playing')); return; }
  const el = document.getElementById(pq[pi]);
  document.querySelectorAll('.item.playing').forEach(e=>e.classList.remove('playing'));
  el.classList.add('playing');
  el.scrollIntoView({block:'center', behavior:'smooth'});
  const a = el.querySelector('audio');
  if(!a){ pi++; playNext(); return; }
  pAudio = a;
  a.onended = () => { pi++; playNext(); };
  a.currentTime = 0;
  a.play().catch(() => { pi++; playNext(); });
}
"#;

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ---------- plain text / markdown ----------

/// Split plain/markdown text into (chapter_title, body) pairs. Markdown `# `
/// headings and txt "CHAPTER ..." lines start new chapters.
pub fn parse_plain(text: &str) -> Vec<(String, String)> {
    let mut chapters: Vec<(String, String)> = Vec::new();
    let mut cur_title = String::new();
    let mut cur = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let heading = trimmed
            .strip_prefix("# ")
            .map(str::to_string)
            .or_else(|| {
                let upper = trimmed.to_uppercase();
                if upper.starts_with("CHAPTER") && trimmed.len() < 90 {
                    Some(trimmed.to_string())
                } else {
                    None
                }
            });
        if let Some(h) = heading {
            if !cur.trim().is_empty() || !cur_title.is_empty() {
                chapters.push((memtake_title(&mut cur_title, "Part"), std::mem::take(&mut cur)));
            }
            cur_title = h;
        } else {
            // Strip residual markdown emphasis/links for cleaner TTS.
            let cleaned = trimmed
                .replace(['*', '_', '`', '[', ']'], "")
                .replace('#', "");
            cur.push_str(&cleaned);
            cur.push(' ');
        }
    }
    if !cur.trim().is_empty() {
        chapters.push((memtake_title(&mut cur_title, "Full Text"), cur));
    }
    chapters
}

fn memtake_title(t: &mut String, default: &str) -> String {
    if t.is_empty() {
        default.to_string()
    } else {
        std::mem::take(t)
    }
}

/// English sentence splitter with an abbreviation guard.
pub fn split_sentences(text: &str) -> Vec<String> {
    const ABBR: [&str; 15] = [
        "mr", "mrs", "ms", "dr", "st", "vs", "etc", "e.g", "i.e", "jr", "sr", "prof", "fig",
        "vol", "inc",
    ];
    let mut sentences = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if matches!(c, '.' | '!' | '?') {
            // Find the next non-space char; a sentence ends if it's uppercase/quote/open paren or EOF.
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j] as char).is_whitespace() {
                j += 1;
            }
            let boundary = if j >= bytes.len() {
                true
            } else {
                let n = bytes[j] as char;
                n.is_uppercase() || matches!(n, '"' | '\'' | '(' | '“' | '‘')
            };
            if boundary {
                // Guard abbreviations: word right before the dot.
                let before: String = text[..i]
                    .chars()
                    .rev()
                    .take_while(|ch| ch.is_alphabetic())
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                let prev_word = text[..i]
                    .split_whitespace()
                    .last()
                    .unwrap_or("")
                    .trim_end_matches(['.', ',', ';', ':'])
                    .to_lowercase();
                let dotted_abbr = prev_word.contains('.')
                    && prev_word.chars().filter(|c| *c == '.').count() > 0
                    && prev_word.len() <= 5;
                if !(c == '.' && (ABBR.contains(&before.to_lowercase().as_str()) || dotted_abbr)) {
                    let s = text[start..j].trim();
                    if !s.is_empty() {
                        sentences.push(s.to_string());
                    }
                    start = j;
                }
            }
        }
        i += 1;
    }
    let rest = text[start..].trim();
    if !rest.is_empty() {
        sentences.push(rest.to_string());
    }
    sentences
}

/// Group sentences into chunks of roughly MIN..MAX words.
pub fn chunk_sentences(sentences: &[String]) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut cur = String::new();
    let mut words = 0;
    for s in sentences {
        let w = s.split_whitespace().count();
        if words >= MIN_CHUNK_WORDS && words + w > MAX_CHUNK_WORDS {
            chunks.push(std::mem::take(&mut cur));
            words = 0;
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(s);
        words += w;
    }
    if !cur.trim().is_empty() {
        chunks.push(cur);
    }
    chunks
}

// ---------- japanese ----------

/// Japanese sentence splitter: break after 。！？ (and ASCII ! ?), keep the
/// punctuation with the sentence.
pub fn split_sentences_ja(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if c.is_whitespace() {
            continue;
        }
        cur.push(c);
        if matches!(c, '。' | '！' | '？' | '!' | '?') {
            let t = cur.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
            cur.clear();
        }
    }
    let t = cur.trim();
    if !t.is_empty() {
        out.push(t.to_string());
    }
    out
}

/// Chunk Japanese sentences by character count (~30-70 chars per chunk).
pub fn chunk_sentences_ja(sentences: &[String]) -> Vec<String> {
    const MIN_CHARS: usize = 30;
    const MAX_CHARS: usize = 70;
    let mut chunks = Vec::new();
    let mut cur = String::new();
    for s in sentences {
        let cur_len = cur.chars().count();
        let s_len = s.chars().count();
        if cur_len >= MIN_CHARS && cur_len + s_len > MAX_CHARS {
            chunks.push(std::mem::take(&mut cur));
        }
        cur.push_str(s);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

// ---------- epub ----------

fn parse_epub(path: &Path) -> Result<(String, Vec<(String, String)>)> {
    let file = fs::File::open(path)?;
    let mut zip = zip::ZipArchive::new(file).context("opening epub as zip")?;

    let container = read_zip_text(&mut zip, "META-INF/container.xml")?;
    let opf_path = xml_attr_value(&container, "rootfile", "full-path")
        .ok_or_else(|| anyhow!("container.xml has no rootfile"))?;
    let opf = read_zip_text(&mut zip, &opf_path)?;
    let opf_dir = opf_path
        .rsplit_once('/')
        .map(|(d, _)| format!("{d}/"))
        .unwrap_or_default();

    let title = xml_tag_text(&opf, "dc:title")
        .or_else(|| xml_tag_text(&opf, "title"))
        .unwrap_or_else(|| "Untitled".to_string());

    // manifest: id -> href; spine: ordered idrefs
    let manifest: Vec<(String, String)> = xml_attrs_pairs(&opf, "item", &["id", "href"])
        .into_iter()
        .map(|(v,)| (v[0].clone(), v[1].clone()))
        .collect();
    let spine: Vec<String> = xml_attrs_pairs(&opf, "itemref", &["idref"])
        .into_iter()
        .map(|(v,)| v[0].clone())
        .collect();

    // toc.ncx carries the real chapter titles mapped to files.
    let ncx = read_ncx_titles(&mut zip);

    let mut chapters = Vec::new();
    for (n, idref) in spine.iter().enumerate() {
        let Some((_, href)) = manifest.iter().find(|(id, _)| id == idref) else {
            continue;
        };
        let full = format!("{opf_dir}{href}");
        let Ok(xhtml) = read_zip_text(&mut zip, &full) else {
            continue;
        };
        let text = strip_html(&xhtml);
        // Skip covers/title pages (threshold works for both English words and
        // Japanese characters, which have no spaces).
        let words = text.split_whitespace().count();
        let chars = text.chars().count();
        if words < 50 && chars < 80 {
            continue;
        }
        let ch_title = ncx
            .iter()
            .find(|(src, _)| {
                full.ends_with(src.as_str())
                    || src.ends_with(href.as_str())
                    || full.ends_with(normalize_split(src).as_str())
                    || normalize_split(src).ends_with(normalize_split(href).as_str())
            })
            .map(|(_, label)| label.clone())
            .or_else(|| first_heading(&xhtml))
            .filter(|t| !t.trim().is_empty() && t.trim() != title.trim());
        match ch_title {
            Some(t) => {
                let body = strip_title_prefix(&text, &t);
                chapters.push((t, body));
            }
            // No real title and nearly empty: TOC / colophon / back matter.
            None if chars >= 500 => chapters.push((format!("Chapter {}", n + 1), text)),
            None => {}
        }
    }
    if chapters.is_empty() {
        return Err(anyhow!("no readable chapters found in epub"));
    }
    // Split files produce duplicate titles; number them.
    let mut counts: HashMap<String, usize> = HashMap::new();
    let total_by_title: HashMap<String, usize> = chapters
        .iter()
        .fold(HashMap::new(), |mut m, (t, _)| {
            *m.entry(t.clone()).or_insert(0) += 1;
            m
        });
    for (t, _) in chapters.iter_mut() {
        if total_by_title.get(t).copied().unwrap_or(0) > 1 {
            let n = counts.entry(t.clone()).or_insert(0);
            *n += 1;
            *t = format!("{t} ({}・{})", *n, total_by_title[t]);
        }
    }
    Ok((title, chapters))
}

/// Remove a leading chapter title from the body text (epub chapters often
/// repeat their heading inline, e.g. "プロローグ 環状八号線から…").
fn strip_title_prefix(text: &str, title: &str) -> String {
    let body = text.trim_start();
    let title_t = title.trim();
    // The heading may itself be followed by a duplicate book title or vice
    // versa; compare on whitespace-stripped text so spacing differences
    // between the toc label and the inline heading don't matter.
    let squashed: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let tsquash: String = title_t.chars().filter(|c| !c.is_whitespace()).collect();
    if !tsquash.is_empty() && squashed.starts_with(&tsquash) {
        // Drop title-length worth of characters from the original body.
        let mut remaining_ts = tsquash.chars().count();
        let mut cut = 0;
        for (i, c) in body.char_indices() {
            if remaining_ts == 0 {
                cut = i;
                break;
            }
            if !c.is_whitespace() {
                remaining_ts -= 1;
            }
            cut = i + c.len_utf8();
        }
        body[cut..]
            .trim_start_matches(|c: char| c.is_whitespace() || c == '　')
            .to_string()
    } else {
        body.to_string()
    }
}

/// Strip `_split_NNN` suffixes so ncx entries match split chapter files.
fn normalize_split(name: &str) -> String {
    match name.find("_split_") {
        Some(i) => {
            let (base, rest) = name.split_at(i);
            match rest.find('.') {
                Some(dot) => format!("{}{}", base, &rest[dot..]),
                None => base.to_string(),
            }
        }
        None => name.to_string(),
    }
}

/// Parse toc.ncx into (content src, navLabel) pairs, in document order.
fn read_ncx_titles(zip: &mut zip::ZipArchive<fs::File>) -> Vec<(String, String)> {
    use quick_xml::events::Event;
    let names: Vec<String> = (0..zip.len())
        .filter_map(|i| {
            zip.by_index(i)
                .ok()
                .and_then(|f| f.name().ok().map(|n| n.into_owned()))
        })
        .collect();
    let Some(ncx_name) = names.iter().find(|n| n.ends_with(".ncx")).cloned() else {
        return Vec::new();
    };
    let Ok(xml) = read_zip_text(zip, &ncx_name) else {
        return Vec::new();
    };
    let mut reader = quick_xml::Reader::from_str(&xml);
    let mut out = Vec::new();
    let mut in_navlabel = false;
    let mut label: Option<String> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let n = e.name().as_ref().to_string();
                let local = n.rsplit(':').next().unwrap_or(&n).to_string();
                if local == "navLabel" {
                    in_navlabel = true;
                } else if local == "content" {
                    let src = e
                        .attributes()
                        .flatten()
                        .find(|a| a.key.as_ref() == "src")
                        .map(|a| a.value.to_string())
                        .unwrap_or_default();
                    if let (Some(l), false) = (label.take(), src.is_empty()) {
                        out.push((src, l));
                    }
                }
            }
            Ok(Event::Text(e)) if in_navlabel => {
                let t = text_content(&e).trim().to_string();
                if !t.is_empty() {
                    label = Some(t);
                }
            }
            Ok(Event::End(e)) => {
                let n = e.name().as_ref().to_string();
                if n.rsplit(':').next().unwrap_or(&n) == "navLabel" {
                    in_navlabel = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

fn read_zip_text(zip: &mut zip::ZipArchive<fs::File>, name: &str) -> Result<String> {
    use std::io::Read;
    let mut f = zip
        .by_name(name)
        .with_context(|| format!("{name} not in epub"))?;
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    Ok(s)
}

/// Find the value of `attr` on the first `<tag ...>` element.
fn xml_attr_value(xml: &str, tag: &str, attr: &str) -> Option<String> {
    xml_attrs_pairs(xml, tag, &[attr])
        .into_iter()
        .next()
        .map(|(v,)| v.into_iter().next().unwrap())
}

fn xml_attrs_pairs<const N: usize>(xml: &str, tag: &str, attrs: &[&str; N]) -> Vec<([String; N],)> {
    use quick_xml::events::Event;
    use quick_xml::Reader;
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.name().as_ref() != tag {
                    continue;
                }
                let mut values: [String; N] = std::array::from_fn(|_| String::new());
                for attr in e.attributes().flatten() {
                    for (i, want) in attrs.iter().enumerate() {
                        if attr.key.as_ref() == *want {
                            values[i] = attr
                                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .map(|c| c.into_owned())
                                .unwrap_or_else(|_| attr.value.to_string());
                        }
                    }
                }
                if values[0].is_empty() {
                    continue;
                }
                out.push((values,));
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

fn text_content(e: &quick_xml::events::BytesText) -> String {
    let raw = e.xml_content(quick_xml::XmlVersion::Implicit1_0);
    quick_xml::escape::unescape(&raw)
        .map(|c| c.into_owned())
        .unwrap_or_else(|_| raw.into_owned())
}

/// Text content of the first `<tag>...</tag>` (namespaced tags match by local name).
fn xml_tag_text(xml: &str, tag: &str) -> Option<String> {
    let local = tag.rsplit(':').next().unwrap_or(tag);
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut in_tag = false;
    while let Ok(ev) = reader.read_event() {
        use quick_xml::events::Event;
        match ev {
            Event::Start(e) => {
                let name = e.name().as_ref().to_string();
                let local_name = name.rsplit(':').next().unwrap_or(&name);
                if local_name == local {
                    in_tag = true;
                }
            }
            Event::Text(e) if in_tag => {
                return Some(text_content(&e).trim().to_string());
            }
            Event::End(_) if in_tag => return None,
            _ => {}
        }
    }
    None
}

/// Strip all tags from xhtml, keeping text with spaces between blocks.
/// `<head>` (book title leaks in from `<title>`) and ruby annotations
/// (`<rt>`/`<rp>` — readings must not be inlined into the base text) are
/// skipped entirely, like scripts and styles.
fn strip_html(xhtml: &str) -> String {
    let mut reader = quick_xml::Reader::from_str(xhtml);
    let mut out = String::new();
    let mut skip_depth = 0usize;
    while let Ok(ev) = reader.read_event() {
        use quick_xml::events::Event;
        match ev {
            Event::Start(e) => {
                let n = e.name().as_ref().to_string();
                if matches!(n.as_str(), "script" | "style" | "head" | "rt" | "rp") {
                    skip_depth += 1;
                } else if skip_depth == 0
                    && matches!(n.as_str(), "p" | "div" | "br" | "h1" | "h2" | "h3" | "li")
                {
                    out.push(' ');
                }
            }
            Event::End(e) => {
                let n = e.name().as_ref().to_string();
                if matches!(n.as_str(), "script" | "style" | "head" | "rt" | "rp")
                    && skip_depth > 0
                {
                    skip_depth -= 1;
                }
            }
            Event::Text(e) if skip_depth == 0 => {
                out.push_str(&text_content(&e));
                out.push(' ');
            }
            Event::Eof => break,
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// First heading text in an xhtml document.
fn first_heading(xhtml: &str) -> Option<String> {
    let mut reader = quick_xml::Reader::from_str(xhtml);
    let mut in_h = false;
    while let Ok(ev) = reader.read_event() {
        use quick_xml::events::Event;
        match ev {
            Event::Start(e) => {
                let n = e.name().as_ref().to_string();
                in_h = matches!(n.as_str(), "h1" | "h2" | "h3" | "title");
            }
            Event::Text(e) if in_h => {
                let t = text_content(&e).trim().to_string();
                if !t.is_empty() {
                    return Some(t);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_sentences_with_abbreviations() {
        let s = split_sentences("Dr. Smith went home. It was late! Was he tired? Yes, he was.");
        assert_eq!(
            s,
            vec![
                "Dr. Smith went home.",
                "It was late!",
                "Was he tired?",
                "Yes, he was."
            ]
        );
    }

    #[test]
    fn splits_quotes() {
        let s = split_sentences("He said no. \"Come back soon.\" She left.");
        assert_eq!(s.len(), 3);
    }

    #[test]
    fn chunks_by_word_count() {
        let sentences: Vec<String> = (0..10)
            .map(|i| format!("This is sentence number {i} with exactly eight words."))
            .collect();
        let chunks = chunk_sentences(&sentences);
        assert!(chunks.len() >= 3);
        assert!(chunks.iter().all(|c| !c.is_empty()));
        assert_eq!(chunks.concat().split_whitespace().count() + chunks.len() - 1, 90);
    }

    #[test]
    fn parses_markdown_chapters() {
        let md = "# Intro\nHello world. This is intro.\n# Middle\nMore text here.\nPlain line.";
        let ch = parse_plain(md);
        assert_eq!(ch.len(), 2);
        assert_eq!(ch[0].0, "Intro");
        assert_eq!(ch[1].0, "Middle");
    }

    #[test]
    fn strips_xhtml() {
        let x = r#"<html><body><h1>Chapter One</h1><p>Hello <b>world</b>.</p><script>var x=1;</script></body></html>"#;
        assert_eq!(first_heading(x), Some("Chapter One".into()));
        assert_eq!(strip_html(x), "Chapter One Hello world .");
    }
}


#[cfg(test)]
mod ja_tests {
    use super::*;

    #[test]
    fn detects_japanese() {
        assert_eq!(detect_lang("吾輩は猫である。名前はまだ無い。どこで生れたかとんと見当がつかぬ。"), "ja");
        assert_eq!(detect_lang("The old house stood at the end of a quiet lane."), "en");
    }

    #[test]
    fn splits_japanese_sentences() {
        let s = split_sentences_ja("吾輩は猫である。名前はまだ無い。本当か？そうだ！");
        assert_eq!(s, vec!["吾輩は猫である。", "名前はまだ無い。", "本当か？", "そうだ！"]);
    }

    #[test]
    fn chunks_japanese_by_chars() {
        let sentences: Vec<String> = (0..10).map(|_| "これはテストの文章です。".to_string()).collect();
        let chunks = chunk_sentences_ja(&sentences);
        assert!(chunks.len() >= 2 && chunks.len() <= 4);
        assert_eq!(chunks.concat(), sentences.concat());
    }
}

#[cfg(test)]
mod epub_tests {
    use super::*;
    use std::io::Write;

    fn make_epub(path: &Path) {
        let f = fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("META-INF/container.xml", opts).unwrap();
        zip.write_all(r#"<?xml version="1.0"?><container xmlns="urn:oasis:names:tc:opendocument:xmlns:container" version="1.0"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#.as_bytes()).unwrap();
        zip.start_file("OEBPS/content.opf", opts).unwrap();
        zip.write_all(r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata><dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">テスト本</dc:title></metadata><manifest><item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c1"/></spine></package>"#.as_bytes()).unwrap();
        zip.start_file("OEBPS/c1.xhtml", opts).unwrap();
        let body = "<html><body><h1>第一章</h1><p>吾輩は猫である。名前はまだ無い。どこで生れたかとんと見当がつかぬ。何でも薄暗いじめじめした所でニャーニャー泣いていた事だけは記憶している。吾輩はここで始めて人間というものを見た。</p></body></html>";
        zip.write_all(body.as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn parses_synthetic_epub() {
        let dir = std::env::temp_dir().join("nd_epub_test");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.epub");
        make_epub(&path);
        let (title, chapters) = parse_epub(&path).unwrap();
        assert_eq!(title, "テスト本");
        assert_eq!(chapters.len(), 1);
        assert_eq!(chapters[0].0, "第一章");
        assert!(chapters[0].1.contains("吾輩は猫である"));
        fs::remove_dir_all(&dir).ok();
    }
}

