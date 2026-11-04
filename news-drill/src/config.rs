use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub omlx_base_url: String,
    pub omlx_api_key: String,
    pub omlx_model: String,
    pub asr_model: String,
    pub tts_model: String,
    pub tts_voice: String,
    /// Voice for Japanese material (book shadowing).
    pub tts_voice_ja: String,
    /// Style instruction for English TTS (empty = none).
    pub tts_instruct: String,
    /// Uploader mid for `news-drill daily`.
    pub daily_mid: String,
    /// Search keywords for `news-drill daily`.
    pub daily_keywords: Vec<String>,
    /// Max new videos processed per daily run.
    pub daily_max: usize,
    /// Skip videos whose bilibili publish date is older than this many days.
    pub daily_max_age_days: u64,
    pub sessdata: String,
    pub output_dir: PathBuf,
    pub practice_dir: PathBuf,
    /// Public HTTPS origins allowed for WebAuthn (passkey): LAN domain and
    /// tailnet domain. The request's Host header picks which one is used.
    pub rp_origins: Vec<String>,
    /// Exercise volume knobs (keep a day's set finishable).
    pub practice: PracticeConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PracticeConfig {
    /// Max Parts (chunks) per topic; each Part gets a Bullets item.
    pub max_chunks: usize,
    /// Shadowing sentences picked per Part (best-scored, not all).
    pub shadow_per_chunk: usize,
    /// Vocab-in-use speaking items per topic.
    pub vocab_items: usize,
    /// Dictation sentences per Part.
    pub dictation_per_chunk: usize,
}

impl Default for PracticeConfig {
    fn default() -> Self {
        Self {
            max_chunks: 3,
            shadow_per_chunk: 2,
            vocab_items: 2,
            dictation_per_chunk: 1,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            omlx_base_url: "http://127.0.0.1:4000/v1".into(),
            omlx_api_key: "jinn".into(),
            omlx_model: "Qwen3.6-35B-A3B-oQ4e-mtp".into(),
            asr_model: "whisper-large-v3-turbo-asr-fp16".into(),
            tts_model: "Qwen3-TTS-12Hz-1.7B-CustomVoice-bf16".into(),
            tts_voice: "aiden".into(),
            tts_voice_ja: "ono_anna".into(),
            tts_instruct: "Read like a calm BBC news anchor, neutral and professional, not dramatic.".into(),
            daily_mid: "62213579".into(),
            daily_keywords: vec!["BBC新闻".into(), "BBC财经新闻".into()],
            daily_max: 2,
            daily_max_age_days: 3,
            sessdata: String::new(),
            output_dir: PathBuf::from("data"),
            practice_dir: PathBuf::from("../learning_guide/english/news-practice"),
            rp_origins: vec![
                "https://jins-mac-studio.local".into(),
                "https://jins-mac-studio.tail35b462.ts.net".into(),
            ],
            practice: PracticeConfig::default(),
        }
    }
}

impl Config {
    /// Load config.toml by searching the current directory and its ancestors.
    /// Creates a default config.toml in the current directory if none exists.
    /// Returns the config and the directory the config file lives in.
    pub fn load() -> Result<(Config, PathBuf)> {
        let start = env::current_dir().context("cannot read current directory")?;
        let mut dir = start.clone();
        loop {
            let candidate = dir.join("config.toml");
            if candidate.is_file() {
                let text = fs::read_to_string(&candidate)
                    .with_context(|| format!("reading {}", candidate.display()))?;
                let mut cfg: Config = toml::from_str(&text)
                    .with_context(|| format!("parsing {}", candidate.display()))?;
                cfg.resolve(&dir);
                return Ok((cfg, dir));
            }
            if !dir.pop() {
                break;
            }
        }
        let cfg = Config::default();
        let text = toml::to_string_pretty(&cfg)?;
        let path = start.join("config.toml");
        fs::write(&path, &text).with_context(|| format!("writing {}", path.display()))?;
        eprintln!("created default config at {}", path.display());
        let mut cfg = cfg;
        cfg.resolve(&start);
        Ok((cfg, start))
    }

    fn resolve(&mut self, root: &Path) {
        if self.output_dir.is_relative() {
            self.output_dir = root.join(&self.output_dir);
        }
        if self.practice_dir.is_relative() {
            self.practice_dir = root.join(&self.practice_dir);
        }
    }

    pub fn video_dir(&self, bvid: &str) -> PathBuf {
        self.output_dir.join(bvid)
    }

    pub fn review_schedule(&self) -> PathBuf {
        self.practice_dir
            .parent()
            .map(|p| p.join("review-schedule.md"))
            .unwrap_or_else(|| PathBuf::from("review-schedule.md"))
    }

    /// Root served over HTTP: the english/ directory (contains news-practice/
    /// and book-shadowing/).
    pub fn serve_root(&self) -> PathBuf {
        self.practice_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.practice_dir.clone())
    }

    pub fn book_dir(&self) -> PathBuf {
        self.serve_root().join("book-shadowing")
    }

    /// Per-user data (records, recordings) lives under data/users/.
    pub fn users_dir(&self) -> PathBuf {
        self.output_dir.join("users")
    }
}
