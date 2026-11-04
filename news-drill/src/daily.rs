use crate::bilibili;
use crate::config::Config;
use crate::{cut, practice, segment, transcribe};
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Deserialize)]
struct SearchHit {
    bvid: String,
    title: String,
    /// Which search keyword (show) this hit came from; "" if unknown.
    #[serde(default)]
    keyword: String,
}

/// Fetch the uploader's latest BBC videos (via the Playwright scraper),
/// skip ones already processed, and run the full pipeline for new ones.
pub fn run(cfg: &Config) -> Result<()> {
    run_logged(cfg, &mut |line| println!("{line}"))?;
    Ok(())
}

/// Same as `run`, but progress lines go to `log`. Returns new-video count.
pub fn run_logged(cfg: &Config, log: &mut dyn FnMut(String)) -> Result<usize> {
    let hits = search_latest(cfg)?;
    if hits.is_empty() {
        log("没有抓到候选视频（scraper 失败或被风控）".into());
        return Ok(0);
    }
    // Only the newest episode of each show is eligible; older episodes are
    // never backfilled, otherwise a missed run leaks stale news into today.
    let candidates = newest_per_show(hits);
    log(format!(
        "{} 个节目最新候选: {}",
        candidates.len(),
        candidates
            .iter()
            .map(|h| format!("[{}] {}", h.keyword, h.title))
            .collect::<Vec<_>>()
            .join(" | ")
    ));
    let found: HashSet<&str> = candidates.iter().map(|h| h.keyword.as_str()).collect();
    for kw in &cfg.daily_keywords {
        if !found.contains(kw.as_str()) {
            log(format!("⚠️ 节目 `{kw}` 没有抓到任何视频"));
        }
    }

    let client = bilibili::client(&cfg.sessdata)?;
    let mut processed = 0;
    for hit in &candidates {
        if processed >= cfg.daily_max {
            break;
        }
        let dir = cfg.video_dir(&hit.bvid);
        if dir.join("meta.json").exists() {
            log(format!("跳过（已处理）: {}", hit.title));
            continue;
        }
        if dir.join("skipped.json").exists() {
            log(format!("跳过（旧新闻，已忽略）: {}", hit.title));
            continue;
        }
        // Freshness: only recent uploads (bilibili pubdate within N days).
        match bilibili::fetch_meta(&client, &hit.bvid) {
            Ok(meta) => {
                if let Some(age) = stale_days(&meta, cfg.daily_max_age_days) {
                    fs::create_dir_all(&dir)?;
                    fs::write(
                        dir.join("skipped.json"),
                        serde_json::to_string_pretty(&serde_json::json!({
                            "reason": "too_old",
                            "age_days": age,
                            "pubdate": meta.pubdate,
                            "title": meta.title,
                        }))?,
                    )?;
                    log(format!("跳过（{age} 天前的旧新闻）: {}", hit.title));
                    continue;
                }
            }
            Err(e) => {
                log(format!("查询视频信息失败（跳过）: {}: {e:#}", hit.bvid));
                continue;
            }
        }
        log(format!("=== 新视频: {} ===", hit.title));
        match process_one(cfg, &hit.bvid) {
            Ok(()) => {
                processed += 1;
                log(format!("✅ 完成: {}", hit.title));
            }
            Err(e) => {
                // Remove meta.json so the next run actually retries this video
                // instead of treating it as processed.
                fs::remove_file(dir.join("meta.json")).ok();
                log(format!("处理 {} 失败: {e:#}（跳过，下次重试）", hit.bvid));
            }
        }
    }
    log(format!("done: {processed} new video(s) processed"));
    Ok(processed)
}

/// Keep only the newest hit of each show. The scraper queries bilibili with
/// order=pubdate, so within each keyword the first hit is the latest episode.
fn newest_per_show(hits: Vec<SearchHit>) -> Vec<SearchHit> {
    let mut seen = HashSet::new();
    hits.into_iter()
        .filter(|h| seen.insert(h.keyword.clone()))
        .collect()
}

/// Age in whole days when the video is older than `max_age_days`, else None.
fn stale_days(meta: &bilibili::Meta, max_age_days: u64) -> Option<u64> {
    if meta.pubdate == 0 {
        return None; // unknown publish time: give it the benefit of the doubt
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let age = now.saturating_sub(meta.pubdate) / 86_400;
    (age > max_age_days).then_some(age)
}

fn process_one(cfg: &Config, bvid: &str) -> Result<()> {
    let bvid = bilibili::download(cfg, bvid)?;
    transcribe::run(cfg, &bvid, false, false)?;
    segment::run(cfg, &bvid, 0, false)?;
    cut::run(cfg, &bvid, false)?;
    practice::run(cfg, &bvid, false)?;
    Ok(())
}

fn search_latest(cfg: &Config) -> Result<Vec<SearchHit>> {
    let scraper = cfg
        .output_dir
        .parent()
        .unwrap_or(&cfg.output_dir)
        .join("scraper")
        .join("latest.js");
    if !scraper.exists() {
        return Err(anyhow!("scraper not found: {}", scraper.display()));
    }
    let out = Command::new("node")
        .arg(&scraper)
        .arg(&cfg.daily_mid)
        .arg(cfg.daily_keywords.join(","))
        .arg("2")
        .output()
        .context("running node scraper (is node installed?)")?;
    if !out.status.success() {
        return Err(anyhow!(
            "scraper failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let hits: Vec<SearchHit> =
        serde_json::from_slice(&out.stdout).context("parsing scraper output")?;
    Ok(hits)
}

/// Install a launchd job that runs `news-drill daily` every day at `time` (HH:MM).
pub fn schedule_install(cfg: &Config, time: &str) -> Result<()> {
    let (hour, minute) = time
        .split_once(':')
        .and_then(|(h, m)| Some((h.parse::<u32>().ok()?, m.parse::<u32>().ok()?)))
        .ok_or_else(|| anyhow!("time must be HH:MM, got `{time}`"))?;
    let exe = std::env::current_exe()?;
    let workdir: PathBuf = cfg
        .output_dir
        .parent()
        .unwrap_or(&cfg.output_dir)
        .to_path_buf();
    let log_dir = cfg.output_dir.join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let label = "com.jin.news-drill";
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>daily</string>
	</array>
	<key>WorkingDirectory</key>
	<string>{workdir}</string>
	<key>EnvironmentVariables</key>
	<dict>
		<key>PATH</key>
		<string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>
	</dict>
	<key>StartCalendarInterval</key>
	<dict>
		<key>Hour</key>
		<integer>{hour}</integer>
		<key>Minute</key>
		<integer>{minute}</integer>
	</dict>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#,
        label = label,
        exe = exe.display(),
        workdir = workdir.display(),
        hour = hour,
        minute = minute,
        log = log_dir.join("daily.log").display()
    );
    let home = dirs::home_dir().ok_or_else(|| anyhow!("no home dir"))?;
    let path = home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{label}.plist"));
    std::fs::write(&path, plist)?;
    let status = Command::new("launchctl")
        .args(["load", "-w"])
        .arg(&path)
        .status()?;
    if !status.success() {
        return Err(anyhow!("launchctl load failed"));
    }
    println!("已安装每日任务：每天 {time} 运行 news-drill daily");
    println!("plist: {}", path.display());
    println!("日志:  {}", log_dir.join("daily.log").display());
    println!("卸载:  launchctl unload -w {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(bvid: &str, keyword: &str) -> SearchHit {
        SearchHit {
            bvid: bvid.into(),
            title: bvid.into(),
            keyword: keyword.into(),
        }
    }

    fn meta_with_pubdate(pubdate: u64) -> bilibili::Meta {
        bilibili::Meta {
            bvid: "BV1".into(),
            cid: 1,
            title: "t".into(),
            duration: 60,
            pubdate,
        }
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[test]
    fn newest_per_show_keeps_only_first_hit_per_keyword() {
        let hits = vec![
            hit("new-news", "BBC新闻"),
            hit("old-news", "BBC新闻"),
            hit("new-biz", "BBC财经新闻"),
            hit("old-biz", "BBC财经新闻"),
        ];
        let kept = newest_per_show(hits);
        let bvids: Vec<&str> = kept.iter().map(|h| h.bvid.as_str()).collect();
        assert_eq!(bvids, ["new-news", "new-biz"]);
    }

    #[test]
    fn stale_days_rejects_old_videos() {
        let old = meta_with_pubdate(now() - 10 * 86_400);
        assert_eq!(stale_days(&old, 3), Some(10));
        let fresh = meta_with_pubdate(now() - 86_400);
        assert_eq!(stale_days(&fresh, 3), None);
        // Unknown pubdate is never treated as stale.
        assert_eq!(stale_days(&meta_with_pubdate(0), 3), None);
    }
}
