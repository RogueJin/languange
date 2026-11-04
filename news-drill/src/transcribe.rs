use crate::bilibili;
use crate::config::Config;
use crate::omlx::Omlx;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub text: String,
    /// Whisper confidence (avg logprob), when the ASR backend provides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_logprob: Option<f64>,
}

pub fn audio_path(cfg: &Config, bvid: &str) -> Result<PathBuf> {
    let dir = cfg.video_dir(bvid);
    for name in ["audio.m4a", "audio.mp3"] {
        let p = dir.join(name);
        if p.exists() {
            return Ok(p);
        }
    }
    Err(anyhow!(
        "no audio found in {} — run `news-drill download` first",
        dir.display()
    ))
}

fn srt_ts(t: f64) -> String {
    let ms = (t.max(0.0) * 1000.0).round() as u64;
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// Render segments as SRT subtitles. `offset` rebases timestamps (for clips)
/// and drops segments that end before it.
pub fn to_srt(segments: &[Segment], offset: f64) -> String {
    let mut out = String::new();
    let mut n = 0;
    for s in segments {
        let end = s.end - offset;
        if end <= 0.0 {
            continue;
        }
        n += 1;
        out.push_str(&format!(
            "{n}\n{} --> {}\n{}\n\n",
            srt_ts(s.start - offset),
            srt_ts(end),
            s.text
        ));
    }
    out
}

pub fn load(cfg: &Config, bvid: &str) -> Result<Vec<Segment>> {
    let path = cfg.video_dir(bvid).join("transcript.json");
    let text = fs::read_to_string(&path).with_context(|| {
        format!(
            "reading {} — run `news-drill transcribe` first",
            path.display()
        )
    })?;
    Ok(serde_json::from_str(&text)?)
}

pub fn run(cfg: &Config, bvid: &str, prefer_cc: bool, force: bool) -> Result<()> {
    let dir = cfg.video_dir(bvid);
    let out = dir.join("transcript.json");
    if out.exists() && !force {
        println!("already transcribed: {}", out.display());
        return Ok(());
    }
    let audio = audio_path(cfg, bvid)?;
    let segments = if prefer_cc {
        match cc_transcript(cfg, bvid) {
            Ok(s) => {
                println!("using bilibili CC subtitles ({} segments)", s.len());
                s
            }
            Err(e) => {
                eprintln!("CC subtitles unavailable ({e:#}); falling back to whisper");
                whisper(cfg, &audio)?
            }
        }
    } else {
        whisper(cfg, &audio)?
    };
    fs::write(&out, serde_json::to_string_pretty(&segments)?)?;
    let srt = dir.join("full.srt");
    fs::write(&srt, to_srt(&segments, 0.0))?;
    println!(
        "transcript saved: {} ({} segments), subtitles: {}",
        out.display(),
        segments.len(),
        srt.display()
    );
    Ok(())
}

fn whisper(cfg: &Config, audio: &Path) -> Result<Vec<Segment>> {
    let omlx = Omlx::new(cfg)?;
    omlx.check()?;
    println!(
        "transcribing {} with {} ...",
        audio.display(),
        cfg.asr_model
    );
    omlx.transcribe(audio)
}

fn cc_transcript(cfg: &Config, bvid: &str) -> Result<Vec<Segment>> {
    let meta = bilibili::load_meta(cfg, bvid)?;
    let client = bilibili::client(&cfg.sessdata)?;
    let v: Value = client
        .get("https://api.bilibili.com/x/player/v2")
        .query(&[("bvid", bvid), ("cid", &meta.cid.to_string())])
        .send()?
        .json()?;
    let subs = v["data"]["subtitle"]["subtitles"]
        .as_array()
        .ok_or_else(|| anyhow!("no subtitle list in player response"))?;
    let pick = subs
        .iter()
        .find(|s| {
            s["lan"]
                .as_str()
                .map(|l| l.starts_with("en"))
                .unwrap_or(false)
        })
        .or_else(|| subs.first())
        .ok_or_else(|| anyhow!("video has no CC subtitles"))?;
    let url = pick["subtitle_url"]
        .as_str()
        .ok_or_else(|| anyhow!("subtitle entry has no URL"))?;
    let url = if let Some(stripped) = url.strip_prefix("//") {
        format!("https://{stripped}")
    } else {
        url.to_string()
    };
    let body: Value = client.get(&url).send()?.json()?;
    let items = body["body"]
        .as_array()
        .ok_or_else(|| anyhow!("subtitle file has no body"))?;
    Ok(items
        .iter()
        .filter_map(|s| {
            Some(Segment {
                start: s["from"].as_f64()?,
                end: s["to"].as_f64()?,
                text: s["content"].as_str()?.trim().to_string(),
                avg_logprob: None,
            })
        })
        .filter(|s| !s.text.is_empty())
        .collect())
}
