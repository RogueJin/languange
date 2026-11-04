use crate::config::Config;
use crate::omlx::Omlx;
use crate::segment::Topic;
use crate::transcribe::Segment;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;

/// A sophisticated word worth actively using, extracted from the topic text.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Vocab {
    pub word: String,
    pub pos: String,
    pub zh: String,
    pub example: String,
}

/// A useful chunk of language (collocation / transition) with a Chinese gloss.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Gloss {
    pub text: String,
    pub zh: String,
}

/// Per-topic target language + a grounded discussion question, produced by the
/// LLM once and cached in data/<bvid>/enrich.json.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TopicEnrich {
    #[serde(default, alias = "advanced_words")]
    pub advanced: Vec<Vocab>,
    #[serde(default)]
    pub phrases: Vec<Gloss>,
    #[serde(default)]
    pub transitions: Vec<Gloss>,
    #[serde(default)]
    pub question: String,
}

impl TopicEnrich {
    /// Flat list of target-language strings for retell checklists/scoring.
    pub fn targets(&self) -> Vec<String> {
        self.advanced
            .iter()
            .map(|v| v.word.clone())
            .chain(self.phrases.iter().map(|g| g.text.clone()))
            .chain(self.transitions.iter().map(|g| g.text.clone()))
            .collect()
    }
}

/// Load the cached enrichment, or generate it (one LLM call per topic) and
/// cache. Falls back to empty enrichment + the segmentation questions when the
/// LLM is unavailable, so practice generation never blocks on this.
pub fn load_or_generate(
    cfg: &Config,
    bvid: &str,
    topics: &[Topic],
    transcript: &[Segment],
) -> Vec<TopicEnrich> {
    let path = cfg.video_dir(bvid).join("enrich.json");
    if let Ok(text) = fs::read_to_string(&path)
        && let Ok(v) = serde_json::from_str::<Vec<TopicEnrich>>(&text)
        && v.len() == topics.len()
    {
        return v;
    }    let out = match generate(cfg, topics, transcript) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("enrich failed ({e:#}), using fallback");
            topics
                .iter()
                .map(|t| TopicEnrich {
                    question: t.questions.first().cloned().unwrap_or_default(),
                    ..Default::default()
                })
                .collect()
        }
    };
    if let Ok(json) = serde_json::to_string_pretty(&out) {
        fs::write(&path, json).ok();
    }
    out
}

fn generate(cfg: &Config, topics: &[Topic], transcript: &[Segment]) -> Result<Vec<TopicEnrich>> {
    let omlx = Omlx::new(cfg)?;
    let mut out = Vec::with_capacity(topics.len());
    for (i, t) in topics.iter().enumerate() {
        let text = topic_text(transcript, t);
        match enrich_one(&omlx, &t.title, &text) {
            Ok(mut e) => {
                sanitize(&mut e, &text);
                if e.question.is_empty() {
                    e.question = t.questions.first().cloned().unwrap_or_default();
                }
                println!(
                    "enrich topic {}: {} words, {} phrases, {} transitions",
                    i + 1,
                    e.advanced.len(),
                    e.phrases.len(),
                    e.transitions.len()
                );
                out.push(e);
            }
            Err(e) => {
                eprintln!("enrich topic {} failed: {e:#}", i + 1);
                out.push(TopicEnrich {
                    question: t.questions.first().cloned().unwrap_or_default(),
                    ..Default::default()
                });
            }
        }
    }
    Ok(out)
}

fn topic_text(transcript: &[Segment], t: &Topic) -> String {
    transcript
        .iter()
        .filter(|s| s.start >= t.start - 0.5 && s.start < t.end)
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn enrich_one(omlx: &Omlx, title: &str, text: &str) -> Result<TopicEnrich> {
    let truncated: String = text.chars().take(6000).collect();
    let system = "You design vocabulary materials for advanced English learners. Output only valid JSON. /no_think";
    let user = format!(
        "Topic: {title}\n\nTranscript:\n{truncated}\n\n\
        Extract target language for an advanced (C1) English learner, ONLY using expressions that appear verbatim in the transcript:\n\
        - advanced_words: 4-6 sophisticated words or phrasal verbs from the text worth actively using. Each: word (exact form as in the text), pos (n./v./adj./adv./phr.v.), zh (concise Chinese gloss), example (a short NEW sentence using the word, <= 15 words)\n\
        - phrases: 3-5 useful collocations or sentence chunks (2-6 words) from the text. Each: text (verbatim), zh\n\
        - transitions: 1-4 linking/transition expressions used in the text (e.g. however, that said, as a result). Each: text (verbatim), zh\n\
        - question: ONE open discussion question in English strictly grounded in THIS topic's content (ask about causes, impacts, trade-offs or the learner's opinion). Do not reference other topics.\n\
        Output ONLY a JSON object: {{\"advanced_words\":[...],\"phrases\":[...],\"transitions\":[...],\"question\":\"...\"}}"
    );
    let mut last_err = anyhow!("no attempt");
    for attempt in 0..2 {
        let prompt = if attempt == 0 {
            user.clone()
        } else {
            format!("{user}\n\nIMPORTANT: output ONLY the raw JSON object, nothing else.")
        };
        let resp = omlx.chat(system, &prompt)?;
        match parse_enrich(&resp) {
            Ok(e) => return Ok(e),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn parse_enrich(resp: &str) -> Result<TopicEnrich> {
    let start = resp.find('{').ok_or_else(|| anyhow!("no JSON object"))?;
    let end = resp.rfind('}').ok_or_else(|| anyhow!("no JSON object"))?;
    let e: TopicEnrich = serde_json::from_str(&resp[start..=end])
        .context("parsing enrich JSON")?;
    Ok(e)
}

/// Drop hallucinated entries whose text does not appear in the transcript,
/// and cap list sizes.
fn sanitize(e: &mut TopicEnrich, text: &str) {
    let lower = text.to_lowercase();
    let contains = |needle: &str| lower.contains(&needle.to_lowercase());
    e.advanced.retain(|v| !v.word.is_empty() && contains(&v.word));
    e.phrases.retain(|g| !g.text.is_empty() && contains(&g.text));
    e.transitions.retain(|g| !g.text.is_empty() && contains(&g.text));
    e.advanced.truncate(6);
    e.phrases.truncate(5);
    e.transitions.truncate(4);
    e.question = e.question.trim().to_string();
}

/// True when a topic is the opening headlines rundown (总), not a full story (分).
pub fn is_brief(t: &Topic) -> bool {
    let t = t.title.to_lowercase();
    t.contains("headline") || t.contains("brief") || t.contains("rundown") || t.contains("preview")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fenced_enrich() {
        let resp = "ok:\n```json\n{\"advanced_words\":[{\"word\":\"thrash out\",\"pos\":\"phr.v.\",\"zh\":\"敲定\",\"example\":\"They met to thrash out a deal.\"}],\"phrases\":[{\"text\":\"associate membership\",\"zh\":\"准会员资格\"}],\"transitions\":[],\"question\":\"Why does membership matter?\"}\n```";
        let e = parse_enrich(resp).unwrap();
        assert_eq!(e.advanced.len(), 1);
        assert_eq!(e.advanced[0].word, "thrash out");
        assert_eq!(e.question, "Why does membership matter?");
        assert_eq!(e.targets(), vec!["thrash out", "associate membership"]);
    }

    #[test]
    fn sanitize_drops_hallucinations() {
        let mut e = TopicEnrich {
            advanced: vec![
                Vocab { word: "plunge".into(), pos: "v.".into(), zh: "暴跌".into(), example: "x".into() },
                Vocab { word: "unobtainium".into(), pos: "n.".into(), zh: "x".into(), example: "x".into() },
            ],
            phrases: vec![Gloss { text: "tech stocks".into(), zh: "科技股".into() }],
            transitions: vec![Gloss { text: "however".into(), zh: "然而".into() }],
            question: String::new(),
        };
        sanitize(&mut e, "Tech stocks plunge. However, metals rose.");
        assert_eq!(e.advanced.len(), 1);
        assert_eq!(e.advanced[0].word, "plunge");
        assert_eq!(e.phrases.len(), 1);
        assert_eq!(e.transitions.len(), 1);
    }

    #[test]
    fn brief_detection() {
        let mk = |t: &str| Topic {
            title: t.into(),
            summary: String::new(),
            start: 0.0,
            end: 1.0,
            keywords: vec![],
            questions: vec![],
        };
        assert!(is_brief(&mk("Headlines Brief")));
        assert!(is_brief(&mk("Today's headlines")));
        assert!(!is_brief(&mk("EU-Canada Associate Membership")));
    }
}
