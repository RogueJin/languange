use crate::config::Config;
use crate::transcribe::Segment;
use anyhow::{anyhow, Context, Result};
use reqwest::blocking::{multipart, Client};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

/// OpenAI-compatible client for the local omlx server.
pub struct Omlx {
    base: String,
    http: Client,
    pub chat_model: String,
    pub asr_model: String,
    pub tts_model: String,
}

impl Omlx {
    pub fn new(cfg: &Config) -> Result<Self> {
        let mut headers = HeaderMap::new();
        if !cfg.omlx_api_key.is_empty() {
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {}", cfg.omlx_api_key))?,
            );
        }
        let http = Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(600))
            .build()?;
        Ok(Self {
            base: cfg.omlx_base_url.trim_end_matches('/').to_string(),
            http,
            chat_model: cfg.omlx_model.clone(),
            asr_model: cfg.asr_model.clone(),
            tts_model: cfg.tts_model.clone(),
        })
    }

    /// Synthesize speech with the given voice, returns mp3 bytes.
    /// `instruct` (optional) steers style/emotion on Qwen3-TTS CustomVoice.
    pub fn speech(&self, text: &str, voice: &str, instruct: Option<&str>) -> Result<Vec<u8>> {
        let mut body = json!({
            "model": self.tts_model,
            "input": text,
            "voice": voice,
            "response_format": "mp3",
        });
        if let Some(i) = instruct.filter(|i| !i.is_empty()) {
            body["instruct"] = json!(i);
        }
        let resp = self
            .http
            .post(format!("{}/audio/speech", self.base))
            .json(&body)
            .send()?
            .error_for_status()?;
        Ok(resp.bytes()?.to_vec())
    }

    pub fn models(&self) -> Result<Vec<String>> {
        let resp: Value = self
            .http
            .get(format!("{}/models", self.base))
            .send()?
            .error_for_status()?
            .json()?;
        Ok(resp["data"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|m| m["id"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Verify the server is reachable and the required models are served.
    pub fn check(&self) -> Result<()> {
        let models = self.models().context(
            "cannot reach the omlx server — start it with `omlx start` (default http://127.0.0.1:4000)",
        )?;
        for required in [&self.chat_model, &self.asr_model] {
            if !models.iter().any(|m| m == required) {
                eprintln!(
                    "warning: model `{required}` is not served by omlx (available: {})",
                    models.join(", ")
                );
            }
        }
        Ok(())
    }

    pub fn chat(&self, system: &str, user: &str) -> Result<String> {
        let body = json!({
            "model": self.chat_model,
            "temperature": 0.2,
            // Reasoning models otherwise burn the whole budget on thinking
            // (observed: 16k reasoning tokens, empty content, finish=length).
            // All callers want direct JSON/text output, so thinking stays off.
            "chat_template_kwargs": {"enable_thinking": false},
            "max_tokens": 16384,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
        });
        let resp: Value = self
            .http
            .post(format!("{}/chat/completions", self.base))
            .json(&body)
            .send()?
            .error_for_status()?
            .json()?;
        resp["choices"][0]["message"]["content"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| anyhow!("unexpected chat completion response: {resp}"))
    }

    /// Transcribe an audio file with segment-level timestamps (whisper verbose_json).
    pub fn transcribe(&self, audio: &Path) -> Result<Vec<Segment>> {
        let form = multipart::Form::new()
            .text("model", self.asr_model.clone())
            .text("response_format", "verbose_json")
            .file("file", audio)
            .with_context(|| format!("reading {}", audio.display()))?;
        let resp = self
            .http
            .post(format!("{}/audio/transcriptions", self.base))
            .multipart(form)
            .send()?
            .error_for_status()?;
        let body: Value = resp.json()?;
        let segments = body["segments"].as_array().ok_or_else(|| {
            let text = body.to_string();
            anyhow!(
                "transcription response has no segments: {}",
                &text[..text.len().min(300)]
            )
        })?;
        Ok(segments
            .iter()
            .filter_map(|s| {
                Some(Segment {
                    start: s["start"].as_f64()?,
                    end: s["end"].as_f64()?,
                    text: s["text"].as_str()?.trim().to_string(),
                    avg_logprob: s["avg_logprob"].as_f64(),
                })
            })
            .filter(|s| !s.text.is_empty())
            .collect())
    }
}
