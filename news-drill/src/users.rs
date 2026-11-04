use crate::config::Config;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub ts: String,
    pub material: String,
    pub item: String,
    /// done | undone | answer
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    /// Recording filename inside the user's recordings dir.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording: Option<String>,
    /// Word alignment produced by scoring (for re-render after reload).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alignment: Option<serde_json::Value>,
}

/// Filesystem-safe directory name for a display name.
pub fn dir_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Extract a cookie value by name from a Cookie header.
pub fn cookie_value<'a>(cookie_header: Option<&'a str>, name: &str) -> Option<&'a str> {
    let header = cookie_header?;
    for part in header.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix(&format!("{name}=")) {
            return Some(value);
        }
    }
    None
}

fn records_path(cfg: &Config, user: &str) -> PathBuf {
    cfg.users_dir().join(dir_name(user)).join("records.jsonl")
}

pub fn append(cfg: &Config, user: &str, event: &Event) -> Result<()> {
    let path = records_path(cfg, user);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(f, "{}", serde_json::to_string(event)?)?;
    Ok(())
}

pub fn all_events(cfg: &Config, user: &str) -> Vec<Event> {
    let path = records_path(cfg, user);
    let Ok(f) = fs::File::open(&path) else {
        return Vec::new();
    };
    BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str(&l).ok())
        .collect()
}

/// Items currently marked done for one material (done/answer add, undone removes).
pub fn done_items(cfg: &Config, user: &str, material: &str) -> Vec<String> {
    let mut done: HashSet<String> = HashSet::new();
    for e in all_events(cfg, user) {
        if e.material != material {
            continue;
        }
        match e.event.as_str() {
            "done" | "answer" => {
                done.insert(e.item.clone());
            }
            "undone" => {
                done.remove(&e.item);
            }
            _ => {}
        }
    }
    let mut v: Vec<String> = done.into_iter().collect();
    v.sort();
    v
}

/// done item ids per material, for the index page.
pub fn progress_by_material(cfg: &Config, user: &str) -> HashMap<String, Vec<String>> {
    let mut done: HashMap<String, HashSet<String>> = HashMap::new();
    for e in all_events(cfg, user) {
        let set = done.entry(e.material.clone()).or_default();
        match e.event.as_str() {
            "done" | "answer" => {
                set.insert(e.item.clone());
            }
            "undone" => {
                set.remove(&e.item);
            }
            _ => {}
        }
    }
    done.into_iter()
        .map(|(m, s)| (m, s.into_iter().collect()))
        .collect()
}

/// Latest answer event per item for one material (for page reload rendering).
pub fn latest_answers(cfg: &Config, user: &str, material: &str) -> HashMap<String, Event> {
    let mut map = HashMap::new();
    for e in all_events(cfg, user) {
        if e.material == material && e.event == "answer" {
            map.insert(e.item.clone(), e);
        }
    }
    map
}

/// Recent answer attempts per item (chronological, newest last), capped —
/// powers the shadowing "3 attempts" slots on page reload.
pub fn answer_attempts(
    cfg: &Config,
    user: &str,
    material: &str,
    per_item: usize,
) -> HashMap<String, Vec<Event>> {
    let mut map: HashMap<String, Vec<Event>> = HashMap::new();
    for e in all_events(cfg, user) {
        if e.material == material && e.event == "answer" {
            let v = map.entry(e.item.clone()).or_default();
            v.push(e);
            if v.len() > per_item {
                v.remove(0);
            }
        }
    }
    map
}

/// Latest answer events (newest first) for a user's history view.
pub fn recent_answers(cfg: &Config, user: &str, limit: usize) -> Vec<Event> {
    let mut answers: Vec<Event> = all_events(cfg, user)
        .into_iter()
        .filter(|e| e.event == "answer")
        .collect();
    answers.reverse();
    answers.truncate(limit);
    answers
}

pub fn recordings_dir(cfg: &Config, user: &str) -> Result<PathBuf> {
    let dir = cfg.users_dir().join(dir_name(user)).join("recordings");
    fs::create_dir_all(&dir).context("creating recordings dir")?;
    Ok(dir)
}

pub fn now_ts() -> String {
    chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_value_parsing() {
        assert_eq!(
            cookie_value(Some("nd_session=abc; other=1"), "nd_session"),
            Some("abc")
        );
        assert_eq!(cookie_value(Some("a=b"), "nd_session"), None);
        assert_eq!(cookie_value(None, "nd_session"), None);
    }

    #[test]
    fn dir_name_sanitizes() {
        assert_eq!(dir_name("Jin 的 iPhone"), "Jin_的_iPhone");
        assert_eq!(dir_name("../../etc"), "______etc");
    }
}
