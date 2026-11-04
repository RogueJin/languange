use crate::config::Config;
use crate::cut;
use anyhow::{anyhow, Context, Result};
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, REFERER, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

#[derive(Debug, Serialize, Deserialize)]
pub struct Meta {
    pub bvid: String,
    pub cid: u64,
    pub title: String,
    pub duration: u64,
    /// Unix publish time; 0 when unknown (meta.json written before this field).
    #[serde(default)]
    pub pubdate: u64,
}

pub fn parse_bvid(input: &str) -> Result<String> {
    let re = Regex::new(r"BV[0-9A-Za-z]{10}")?;
    re.find(input)
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| anyhow!("no BV id found in `{input}`"))
}

pub fn client(sessdata: &str) -> Result<Client> {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(UA));
    headers.insert(REFERER, HeaderValue::from_static("https://www.bilibili.com"));
    let jar = std::sync::Arc::new(reqwest::cookie::Jar::default());
    if !sessdata.is_empty() {
        let url: reqwest::Url = "https://api.bilibili.com".parse()?;
        jar.add_cookie_str(&format!("SESSDATA={sessdata}"), &url);
    }
    let client = Client::builder()
        .default_headers(headers)
        .cookie_provider(jar)
        .timeout(Duration::from_secs(300))
        .build()?;
    // Warm up anonymous cookies (buvid3): the view/playurl APIs return an
    // error page instead of JSON when the request carries no cookies at all.
    if let Ok(resp) = client.get("https://www.bilibili.com").send() {
        drop(resp);
    }
    Ok(client)
}

pub fn fetch_meta(client: &Client, bvid: &str) -> Result<Meta> {
    let v: Value = client
        .get("https://api.bilibili.com/x/web-interface/view")
        .query(&[("bvid", bvid)])
        .send()?
        .json()
        .context("parsing view API response")?;
    if v["code"].as_i64() != Some(0) {
        return Err(anyhow!("bilibili view API error: {}", v["message"]));
    }
    let data = &v["data"];
    Ok(Meta {
        bvid: bvid.to_string(),
        cid: data["cid"]
            .as_u64()
            .ok_or_else(|| anyhow!("view API response has no cid"))?,
        title: data["title"].as_str().unwrap_or("untitled").to_string(),
        duration: data["duration"].as_u64().unwrap_or(0),
        pubdate: data["pubdate"].as_u64().unwrap_or(0),
    })
}

pub fn load_meta(cfg: &Config, bvid: &str) -> Result<Meta> {
    let path = cfg.video_dir(bvid).join("meta.json");
    let text = fs::read_to_string(&path)
        .with_context(|| format!("reading {} — run `news-drill download` first", path.display()))?;
    Ok(serde_json::from_str(&text)?)
}

/// Download the audio track of a bilibili video. Returns the BV id.
pub fn download(cfg: &Config, input: &str) -> Result<String> {
    let bvid = parse_bvid(input)?;
    let dir = cfg.video_dir(&bvid);
    fs::create_dir_all(&dir)?;
    let audio = dir.join("audio.m4a");
    if audio.exists() {
        println!("already downloaded: {}", audio.display());
        return Ok(bvid);
    }

    let client = client(&cfg.sessdata)?;
    let meta = fetch_meta(&client, &bvid)?;
    println!(
        "downloading: {} ({}:{:02})",
        meta.title,
        meta.duration / 60,
        meta.duration % 60
    );

    let playurl: Value = client
        .get("https://api.bilibili.com/x/player/playurl")
        .query(&[
            ("bvid", meta.bvid.as_str()),
            ("cid", &meta.cid.to_string()),
            ("fnval", "16"),
            ("fnver", "0"),
        ])
        .send()?
        .json()
        .context("parsing playurl API response")?;
    if playurl["code"].as_i64() != Some(0) {
        return Err(anyhow!(
            "bilibili playurl API error: {}",
            playurl["message"]
        ));
    }

    let m4s = dir.join("audio.m4s");
    let audios = playurl["data"]["dash"]["audio"].as_array();
    match audios {
        Some(list) if !list.is_empty() => {
            // Pick the highest-bandwidth audio stream.
            let best = list
                .iter()
                .max_by_key(|a| a["bandwidth"].as_u64().unwrap_or(0))
                .unwrap();
            let url = best["baseUrl"]
                .as_str()
                .or_else(|| best["base_url"].as_str())
                .ok_or_else(|| anyhow!("audio stream has no URL"))?;
            download_to(&client, url, &m4s)?;
        }
        _ => {
            // Fallback: progressive MP4 (video+audio), audio extracted below.
            let url = playurl["data"]["durl"][0]["url"]
                .as_str()
                .ok_or_else(|| anyhow!("playurl response has neither dash audio nor durl"))?;
            download_to(&client, url, &m4s)?;
        }
    }

    // Convert the DASH fragment to a plain m4a container.
    let convert = cut::ffmpeg(&[
        "-y".into(),
        "-i".into(),
        m4s.clone().into_os_string(),
        "-vn".into(),
        "-c:a".into(),
        "copy".into(),
        audio.clone().into_os_string(),
    ]);
    if convert.is_err() {
        cut::ffmpeg(&[
            "-y".into(),
            "-i".into(),
            m4s.clone().into_os_string(),
            "-vn".into(),
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            "128k".into(),
            audio.clone().into_os_string(),
        ])?;
    }
    fs::remove_file(&m4s).ok();

    fs::write(
        dir.join("meta.json"),
        serde_json::to_string_pretty(&meta)?,
    )?;
    println!("saved: {}", audio.display());
    Ok(bvid)
}

fn download_to(client: &Client, url: &str, path: &PathBuf) -> Result<()> {
    let mut resp = client.get(url).send()?.error_for_status()?;
    let mut file = fs::File::create(path)?;
    resp.copy_to(&mut file)?;
    Ok(())
}
