use crate::auth::Auth;
use crate::config::Config;
use crate::omlx::Omlx;
use crate::practice::{self, Item};
use crate::score;
use crate::users;
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const MAX_BODY: usize = 60 * 1024 * 1024;

/// Shared state for the manual "refresh news" button: at most one background
/// `daily` run at a time, with a small rolling log for the UI to poll.
#[derive(Default)]
struct RefreshState {
    running: bool,
    log: VecDeque<String>,
    /// (new_videos, summary) of the last finished run.
    finished: Option<(usize, String)>,
}

type Refresh = Arc<Mutex<RefreshState>>;

/// Serve the learning_guide/english directory over the LAN with passkey login,
/// progress tracking, recording upload/scoring and TTS endpoints.
pub fn run(cfg: &Config, port: u16) -> Result<()> {
    let root = cfg.serve_root();
    let auth = Auth::new(cfg.output_dir.join("auth"), &cfg.rp_origins)?;
    let server = Server::http(("0.0.0.0", port))
        .map_err(|e| anyhow!("cannot bind port {port}: {e}"))?;
    println!("serving {}", root.display());
    println!("local:   http://127.0.0.1:{port}/");
    for o in &cfg.rp_origins {
        println!("access:  {o}/");
    }
    if auth.passkeys().is_empty() {
        println!("⚑ 还没有注册的设备。新设备注册码: {}", auth.setup_code()?);
        println!("  （注册码也保存在 data/auth/setup-code）");
    }
    let refresh: Refresh = Arc::new(Mutex::new(RefreshState::default()));
    for req in server.incoming_requests() {
        if let Err(e) = handle(cfg, &auth, &refresh, req) {
            eprintln!("request error: {e:#}");
        }
    }
    Ok(())
}

fn json_body(req: &mut Request) -> Result<Value> {
    let body = read_body(req)?;
    Ok(serde_json::from_slice(&body).unwrap_or_default())
}

fn ceremony_headers() -> Vec<Header> {
    vec![Header::from_bytes("Content-Type", "application/json").unwrap()]
}

fn set_cookie(name: &str, value: &str, max_age: i64) -> Header {
    Header::from_bytes(
        "Set-Cookie",
        format!("{name}={value}; Path=/; Max-Age={max_age}; SameSite=Lax; HttpOnly"),
    )
    .unwrap()
}

fn handle(cfg: &Config, auth: &Auth, refresh: &Refresh, mut req: Request) -> Result<()> {
    let method = req.method().clone();
    let url = req.url().to_string();
    let path = url.split(['?', '#']).next().unwrap_or("/").to_string();
    let cookie = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Cookie"))
        .map(|h| h.value.to_string());
    let session_token = users::cookie_value(cookie.as_deref(), "nd_session").map(String::from);
    let session = session_token
        .as_deref()
        .and_then(|t| auth.session(t))
        .map(|s| s.name);
    let ceremony = users::cookie_value(cookie.as_deref(), "nd_ceremony")
        .unwrap_or("")
        .to_string();
    let host = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Host"))
        .map(|h| h.value.to_string())
        .unwrap_or_default();

    match (method.clone(), path.as_str()) {
        (Method::Get, "/login") => respond_html(req, login_page(&cfg.rp_origins)),
        (Method::Post, "/auth/register/options") => {
            let v = json_body(&mut req)?;
            match auth.register_options(
                &host,
                v["code"].as_str().unwrap_or(""),
                v["name"].as_str().unwrap_or(""),
            ) {
                Ok((payload, binding)) => {
                    let mut headers = ceremony_headers();
                    headers.push(set_cookie("nd_ceremony", &binding, 300));
                    respond_with(req, StatusCode(200), headers, payload.to_string().into_bytes())
                }
                Err(e) => respond_json(req, StatusCode(403), json!({"error": format!("{e:#}")})),
            }
        }
        (Method::Post, "/auth/register/finish") => {
            let v = json_body(&mut req)?;
            match auth.register_finish(
                &host,
                v["id"].as_str().unwrap_or(""),
                &ceremony,
                v["credential"].clone(),
            ) {
                Ok((tok, name)) => {
                    let mut headers = ceremony_headers();
                    headers.push(set_cookie("nd_session", &tok, 30 * 24 * 3600));
                    headers.push(set_cookie("nd_ceremony", "", 0));
                    respond_with(
                        req,
                        StatusCode(200),
                        headers,
                        json!({"ok": true, "name": name}).to_string().into_bytes(),
                    )
                }
                Err(e) => respond_json(req, StatusCode(403), json!({"error": format!("{e:#}")})),
            }
        }
        (Method::Post, "/auth/login/options") => match auth.login_options(&host) {
            Ok((payload, binding)) => {
                let mut headers = ceremony_headers();
                headers.push(set_cookie("nd_ceremony", &binding, 300));
                respond_with(req, StatusCode(200), headers, payload.to_string().into_bytes())
            }
            Err(e) => respond_json(req, StatusCode(403), json!({"error": format!("{e:#}")})),
        },
        (Method::Post, "/auth/login/finish") => {
            let v = json_body(&mut req)?;
            match auth.login_finish(
                &host,
                v["id"].as_str().unwrap_or(""),
                &ceremony,
                v["credential"].clone(),
            ) {
                Ok((tok, name)) => {
                    let mut headers = ceremony_headers();
                    headers.push(set_cookie("nd_session", &tok, 30 * 24 * 3600));
                    headers.push(set_cookie("nd_ceremony", "", 0));
                    respond_with(
                        req,
                        StatusCode(200),
                        headers,
                        json!({"ok": true, "name": name}).to_string().into_bytes(),
                    )
                }
                Err(e) => respond_json(req, StatusCode(403), json!({"error": format!("{e:#}")})),
            }
        }
        (Method::Get, "/ca.crt") => {
            // CA certificate for one-time iPhone trust setup (public on purpose:
            // it is a public cert needed before the first login).
            let path = cfg
                .output_dir
                .parent()
                .map(|p| p.join("deploy").join("ca.crt"))
                .unwrap_or_else(|| PathBuf::from("deploy/ca.crt"));
            match fs::read(&path) {
                Ok(data) => respond_with(
                    req,
                    StatusCode(200),
                    vec![
                        Header::from_bytes("Content-Type", "application/x-x509-ca-cert").unwrap(),
                        Header::from_bytes("Content-Disposition", "attachment; filename=ca.crt")
                            .unwrap(),
                    ],
                    data,
                ),
                Err(_) => respond(req, StatusCode(404), "text/plain", b"no ca.crt".to_vec()),
            }
        }
        (Method::Post, "/api/logout") => {
            if let Some(tok) = session_token.as_deref() {
                auth.logout(tok).ok();
            }
            respond_with(
                req,
                StatusCode(200),
                vec![
                    Header::from_bytes("Content-Type", "application/json").unwrap(),
                    set_cookie("nd_session", "", 0),
                ],
                b"{}".to_vec(),
            )
        }
        _ => {
            // Everything below requires a passkey session.
            let Some(user) = session else {
                if path.starts_with("/api/") {
                    return respond_json(req, StatusCode(401), json!({"error": "login required"}));
                }
                return redirect(req, "/login");
            };
            route(cfg, req, method, &path, &url, &user, refresh)
        }
    }
}

fn route(
    cfg: &Config,
    mut req: Request,
    method: Method,
    path: &str,
    url: &str,
    user: &str,
    refresh: &Refresh,
) -> Result<()> {
    let root = cfg.serve_root();
    match (method, path) {
        (Method::Get, "/") => {
            let https = req.headers().iter().any(|h| {
                h.field.equiv("X-Forwarded-Proto") && h.value.as_str() == "https"
            });
            respond_html(req, index_page(cfg, user, https))
        }
        (Method::Get, p) if p.starts_with("/recordings/") => {
            // Only the owner may play their recordings.
            let rel = p.trim_start_matches("/recordings/");
            let (owner, file) = match rel.split_once('/') {
                Some((o, f)) if !f.is_empty() && !f.contains("..") && !f.contains('/') => (o, f),
                _ => return respond(req, StatusCode(403), "text/plain", b"forbidden".to_vec()),
            };
            if users::dir_name(user) != owner {
                return respond_json(req, StatusCode(403), json!({"error": "只能播放自己的录音"}));
            }
            let path = cfg.users_dir().join(owner).join("recordings").join(file);
            if path.is_file() {
                serve_file(req, &path)
            } else {
                respond(req, StatusCode(404), "text/plain", b"not found".to_vec())
            }
        }
        // Per-chunk vocab/grammar analysis (cached on first call).
        (Method::Get, "/api/book/analyze") => {
            let material = qparam(url, "material").unwrap_or_default();
            let item = qparam(url, "item").unwrap_or_default();
            match crate::book::analyze(cfg, &material, &item) {
                Ok(v) => respond_json(req, StatusCode(200), v),
                Err(e) => respond_json(req, StatusCode(500), json!({"error": format!("{e:#}")})),
            }
        }
        (Method::Get, "/api/records") => {            let material = qparam(url, "material").unwrap_or_default();
            let map = users::latest_answers(cfg, user, &material);
            let attempts = users::answer_attempts(cfg, user, &material, 3);
            let out: HashMap<String, Value> = map
                .into_iter()
                .map(|(item, e)| {
                    let at: Vec<Value> = attempts
                        .get(&item)
                        .map(|v| {
                            v.iter()
                                .map(|a| {
                                    json!({
                                        "score": a.score,
                                        "recording_url": a.recording.as_ref().map(|f| format!("/recordings/{}/{}", users::dir_name(user), f)),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    (
                        item,
                        json!({
                            "score": e.score,
                            "feedback": e.feedback,
                            "transcript": e.transcript,
                            "alignment": e.alignment,
                            "recording_url": e.recording.map(|f| format!("/recordings/{}/{}", users::dir_name(user), f)),
                            "attempts": at,
                        }),
                    )
                })
                .collect();
            respond_json(req, StatusCode(200), json!({"records": out}))
        }
        // Discussion round 2: generate a follow-up question grounded in the
        // learner's own answer.
        (Method::Post, "/api/discuss/followup") => {
            let body = read_body(&mut req)?;
            let v: Value = serde_json::from_slice(&body).unwrap_or_default();
            let material = v["material"].as_str().unwrap_or("");
            let item = v["item"].as_str().unwrap_or("");
            let question = v["question"].as_str().unwrap_or("");
            let transcript = v["transcript"].as_str().unwrap_or("");
            if material.is_empty() || item.is_empty() || transcript.is_empty() {
                return respond_json(req, StatusCode(400), json!({"error": "missing fields"}));
            }
            match score::discuss_followup(cfg, material, item, question, transcript) {
                Ok(q) => respond_json(req, StatusCode(200), json!({"question": q})),
                Err(e) => respond_json(req, StatusCode(500), json!({"error": format!("{e:#}")})),
            }
        }
        (Method::Get, "/api/progress") => {
            let material = qparam(url, "material").unwrap_or_default();
            let done = users::done_items(cfg, user, &material);
            respond_json(req, StatusCode(200), json!({"done": done}))
        }
        (Method::Post, "/api/progress") => {
            let body = read_body(&mut req)?;
            let v: Value = serde_json::from_slice(&body).unwrap_or_default();
            let material = v["material"].as_str().unwrap_or("").to_string();
            let item = v["item"].as_str().unwrap_or("").to_string();
            let done = v["done"].as_bool().unwrap_or(true);
            if material.is_empty() || item.is_empty() {
                return respond_json(req, StatusCode(400), json!({"error": "missing fields"}));
            }
            users::append(
                cfg,
                user,
                &users::Event {
                    ts: users::now_ts(),
                    material,
                    item,
                    event: if done { "done".into() } else { "undone".into() },
                    score: None,
                    transcript: None,
                    feedback: None,
                    recording: None,
                    alignment: None,
                },
            )?;
            respond_json(req, StatusCode(200), json!({"ok": true}))
        }
        (Method::Post, "/api/materials/delete") => {
            let body = read_body(&mut req)?;
            let v: Value = serde_json::from_slice(&body).unwrap_or_default();
            let material = v["material"].as_str().unwrap_or("").to_string();
            match delete_material(cfg, &material) {
                Ok(()) => respond_json(req, StatusCode(200), json!({"ok": true})),
                Err(e) => respond_json(req, StatusCode(400), json!({"error": format!("{e:#}")})),
            }
        }
        (Method::Post, "/api/answer") => {
            let content_type = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Content-Type"))
                .map(|h| h.value.to_string())
                .unwrap_or_default();
            let body = read_body(&mut req)?;
            let mp = parse_multipart(&content_type, &body)?;
            let material = mp.fields.get("material").cloned().unwrap_or_default();
            let item = mp.fields.get("item").cloned().unwrap_or_default();
            let question = mp.fields.get("question").cloned();
            let Some((filename, data)) = mp.file else {
                return respond_json(req, StatusCode(400), json!({"error": "no audio file"}));
            };
            if data.len() < 1000 {
                return respond_json(req, StatusCode(400), json!({"error": "录音是空的（可能是录音太短或麦克风被占用），请重新录制"}));
            }
            let ext = filename.rsplit('.').next().unwrap_or("m4a").to_string();
            match score::score_answer(cfg, user, &material, &item, &data, &ext, question.as_deref()) {
                Ok(result) => respond_json(req, StatusCode(200), result),
                Err(e) => respond_json(req, StatusCode(500), json!({"error": format!("{e:#}")})),
            }
        }
        // Lightweight transcribe-only endpoint for short voice confirmations
        // (drill retry yes/no). No recording is saved and nothing is logged.
        (Method::Post, "/api/listen") => {
            let content_type = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Content-Type"))
                .map(|h| h.value.to_string())
                .unwrap_or_default();
            let body = read_body(&mut req)?;
            let mp = parse_multipart(&content_type, &body)?;
            let Some((filename, data)) = mp.file else {
                return respond_json(req, StatusCode(400), json!({"error": "no audio file"}));
            };
            if data.len() < 1000 {
                return respond_json(req, StatusCode(400), json!({"error": "录音是空的，请重试"}));
            }
            let ext = filename.rsplit('.').next().unwrap_or("m4a");
            let tmp = std::env::temp_dir().join(format!(
                "nd-listen-{}-{}.{ext}",
                std::process::id(),
                users::now_ts().replace([':', '-'], "")
            ));
            let result = (|| -> Result<Value> {
                fs::write(&tmp, &data)?;
                let omlx = Omlx::new(cfg)?;
                let segments = omlx.transcribe(&tmp).context("whisper transcription failed")?;
                let text = segments
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                Ok(json!({"text": text.trim()}))
            })();
            fs::remove_file(&tmp).ok();
            match result {
                Ok(v) => respond_json(req, StatusCode(200), v),
                Err(e) => respond_json(req, StatusCode(500), json!({"error": format!("{e:#}")})),
            }
        }
        (Method::Get, "/api/tts") => {
            let text = qparam(url, "text").unwrap_or_default();
            if text.is_empty() || text.chars().count() > 2000 {
                return respond_json(req, StatusCode(400), json!({"error": "bad text"}));
            }
            match tts_cached(cfg, &text) {
                Ok(mp3) => respond_with(
                    req,
                    StatusCode(200),
                    vec![
                        Header::from_bytes("Content-Type", "audio/mpeg").unwrap(),
                        Header::from_bytes("Cache-Control", "no-store").unwrap(),
                    ],
                    mp3,
                ),
                Err(e) => respond_json(req, StatusCode(500), json!({"error": format!("{e:#}")})),
            }
        }
        (Method::Get, "/api/drill/items") => {
            let material = qparam(url, "material").unwrap_or_default();
            let items_path = root.join(&material).join("items.json");
            let v: Value = match fs::read_to_string(&items_path) {
                Ok(t) => serde_json::from_str(&t)?,
                Err(_) => return respond_json(req, StatusCode(404), json!({"error": "not found"})),
            };
            let items: Vec<Item> = serde_json::from_value(v["items"].clone())?;
            let drill: Vec<Value> = items
                .iter()
                .filter(|i| i.exercise != "dictation" && i.exercise != "order" && !i.tts_text.is_empty())
                .map(|i| {
                    json!({
                        "id": i.id,
                        "exercise": i.exercise,
                        "topic": i.topic,
                        "topic_title": i.topic_title,
                        "tts_text": i.tts_text,
                        "clip": i.clip,
                        "audio": i.audio,
                    })
                })
                .collect();
            let title = v["title"].as_str().unwrap_or("").to_string();
            respond_json(req, StatusCode(200), json!({"title": title, "items": drill}))
        }
        // Manual news refresh: POST starts a background `daily` run (idempotent
        // — returns immediately if one is already running), GET polls status.
        (Method::Post, "/api/news/refresh") => {
            let mut st = refresh.lock().unwrap();
            if st.running {
                return respond_json(req, StatusCode(200), json!({"ok": true, "running": true}));
            }
            st.running = true;
            st.log.clear();
            st.finished = None;
            st.log.push_back("开始抓取最新新闻...".into());
            let cfg2 = cfg.clone();
            let refresh2 = refresh.clone();
            std::thread::spawn(move || {
                let result = crate::daily::run_logged(&cfg2, &mut |line| {
                    eprintln!("[refresh] {line}");
                    let mut st = refresh2.lock().unwrap();
                    if st.log.len() >= 50 {
                        st.log.pop_front();
                    }
                    st.log.push_back(line);
                });
                let mut st = refresh2.lock().unwrap();
                st.running = false;
                st.finished = Some(match result {
                    Ok(0) => (0, "完成：没有新视频".to_string()),
                    Ok(n) => (n, format!("完成：新增 {n} 个练习")),
                    Err(e) => (0, format!("抓取失败：{e:#}")),
                });
            });
            respond_json(req, StatusCode(200), json!({"ok": true, "running": true}))
        }
        (Method::Get, "/api/news/refresh") => {
            let st = refresh.lock().unwrap();
            let (new, finished) = st
                .finished
                .clone()
                .map(|(n, s)| (Some(n), Some(s)))
                .unwrap_or((None, None));
            respond_json(
                req,
                StatusCode(200),
                json!({"running": st.running, "log": st.log, "new": new, "finished": finished}),
            )
        }
        (Method::Post, "/api/books/import") => {
            let content_type = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Content-Type"))
                .map(|h| h.value.to_string())
                .unwrap_or_default();
            let body = read_body(&mut req)?;
            let mp = parse_multipart(&content_type, &body)?;
            let Some((filename, data)) = mp.file else {
                return respond_json(req, StatusCode(400), json!({"error": "no file"}));
            };
            let safe: String = filename
                .chars()
                .map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
                .collect();
            let inbox = cfg.output_dir.join("inbox");
            fs::create_dir_all(&inbox)?;
            let path = inbox.join(format!("{}-{safe}", users::now_ts().replace([':', '-'], "")));
            fs::write(&path, &data)?;
            let title = mp
                .fields
                .get("title")
                .cloned()
                .filter(|t| !t.is_empty())
                .or_else(|| {
                    Path::new(&filename)
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                });
            match crate::book::import(cfg, &path, title.as_deref()) {
                Ok((slug, lang)) => {
                    // Kick off chapter-1 TTS in the background so the user can
                    // close the page; audio appears on the book page when ready.
                    let cfg2 = cfg.clone();
                    let slug2 = slug.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = crate::book::tts(&cfg2, &slug2, None, false) {
                            eprintln!("background TTS for {slug2} failed: {e:#}");
                        }
                    });
                    // Chapter practice (vocab/grammar/retell) in the background too.
                    let cfg3 = cfg.clone();
                    let slug3 = slug.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = crate::book::enrich(&cfg3, &slug3, false) {
                            eprintln!("background enrich for {slug3} failed: {e:#}");
                        }
                    });
                    respond_json(
                        req,
                        StatusCode(200),
                        json!({"ok": true, "slug": slug, "lang": lang, "tts": "generating chapter 1 in background"}),
                    )
                }
                Err(e) => respond_json(req, StatusCode(500), json!({"error": format!("{e:#}")})),
            }
        }
        (Method::Get, _) => serve_static(&root, req, path, url),
        _ => respond_json(req, StatusCode(405), json!({"error": "method not allowed"})),
    }
}

/// Delete a material: practice dir + raw data + review-schedule entries.
/// Only allow the three known material path shapes.
fn delete_material(cfg: &Config, material: &str) -> Result<()> {
    let (root, name) = if let Some(rest) = material.strip_prefix("news-practice/") {
        (cfg.practice_dir.clone(), rest)
    } else if let Some(rest) = material.strip_prefix("book-shadowing/") {
        (cfg.book_dir(), rest)
    } else if let Some(rest) = material.strip_prefix("ja/book-shadowing/") {
        (crate::book::dir_for(cfg, "ja"), rest)
    } else {
        return Err(anyhow!("非法的 material 路径"));
    };
    if name.is_empty() || name.contains("..") || name.contains('/') {
        return Err(anyhow!("非法的 material 名称"));
    }
    let dir = root.join(name);
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    // News videos also have raw downloads keyed by BV id (dir name is
    // "<date>-<bvid>").
    if material.starts_with("news-practice/") {
        if let Some(bvid) = name.rsplit('-').next().filter(|s| s.starts_with("BV")) {
            let data_dir = cfg.video_dir(bvid);
            if data_dir.exists() {
                fs::remove_dir_all(&data_dir)?;
            }
        }
        // Remove review-schedule entries pointing at the deleted practice.
        let schedule = cfg.review_schedule();
        if let Ok(content) = fs::read_to_string(&schedule) {
            let kept: Vec<&str> = content
                .lines()
                .filter(|l| !l.contains(&format!("news-practice/{name}/")))
                .collect();
            fs::write(&schedule, kept.join("\n") + "\n")?;
        }
    }
    Ok(())
}

fn tts_cached(cfg: &Config, text: &str) -> Result<Vec<u8>> {
    // Pick the voice by the text's language: Japanese books get the Japanese
    // voice (no English anchor instruct), everything else the English voice.
    let ja = crate::book::detect_lang(text) == "ja";
    let voice = if ja { &cfg.tts_voice_ja } else { &cfg.tts_voice };
    let instruct = if ja {
        Some(crate::book::JA_TTS_INSTRUCT)
    } else if cfg.tts_instruct.is_empty() {
        None
    } else {
        Some(cfg.tts_instruct.as_str())
    };
    let dir = cfg.output_dir.join("tts");
    fs::create_dir_all(&dir)?;
    let key: String = Sha1::digest(format!("{}|{:?}|{}", voice, instruct, text))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let path = dir.join(format!("{key}.mp3"));
    if path.exists() {
        return Ok(fs::read(&path)?);
    }
    let omlx = Omlx::new(cfg)?;
    let mp3 = omlx.speech(text, voice, instruct)?;
    fs::write(&path, &mp3)?;
    Ok(mp3)
}

// ---------- index / login pages ----------

fn login_page(origins: &[String]) -> String {
    let hosts: Vec<String> = origins
        .iter()
        .filter_map(|o| url::Url::parse(o).ok())
        .filter_map(|u| u.host_str().map(String::from))
        .collect();
    let hosts_js = serde_json::to_string(&hosts).unwrap_or_else(|_| "[]".into());
    format!(
        "<!DOCTYPE html><html><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>News Drill</title><style>{css}\
         .tabs button{{background:none;border:none;color:var(--muted);font-size:1rem;padding:.4em .8em;cursor:pointer}}\
         .tabs button.on{{color:var(--accent);border-bottom:2px solid var(--accent)}}\
         input{{display:block;font-size:1.1rem;padding:.5em;width:100%;margin:.4em 0;background:var(--card);color:var(--fg);border:1px solid var(--border);border-radius:8px}}\
         .big{{font-size:1.1rem;padding:.7em;width:100%;margin-top:.6em}}\
         </style></head><body>\
         <h1>News Drill</h1>\
         <div class=tabs><button id=tabL class=on onclick=\"show('L')\">👆 登录</button><button id=tabR onclick=\"show('R')\">📱 注册新设备</button></div>\
         <div id=paneL><p class=meta>用这台设备的指纹 / 面容登录，什么都不用记</p>\
         <button class=\"recbtn big\" onclick=\"doLogin()\">用 Passkey 登录</button></div>\
         <div id=paneR style=\"display:none\"><p class=meta>第一次用这台设备？输入名字和注册码（注册码在 Mac 终端 <code>news-drill serve</code> 输出里，或 data/auth/setup-code）</p>\
         <input id=regName autocomplete=off placeholder=\"你的名字，如 Jin\">\
         <input id=regCode autocomplete=off placeholder=\"注册码\">\
         <button class=\"recbtn big\" onclick=\"doRegister()\">注册这台设备</button></div>\
         <p id=err style=\"color:#d33\"></p>{help}\
         <script>window.__HOSTS={hosts_js};</script><script>{js}</script></body></html>",
        css = practice::APP_CSS,
        help = setup_help(),
        js = PASSKEY_JS,
        hosts_js = hosts_js
    )
}

const PASSKEY_JS: &str = r#"
if(window.__HOSTS && !window.__HOSTS.includes(location.hostname)){
  err('当前地址不能用于 Passkey 登录，请改用 ' + window.__HOSTS.map(h=>'https://'+h).join(' 或 ') + ' 打开');
}
function show(t){
  document.getElementById('paneL').style.display = t==='L'?'block':'none';
  document.getElementById('paneR').style.display = t==='R'?'block':'none';
  document.getElementById('tabL').className = t==='L'?'on':'';
  document.getElementById('tabR').className = t==='R'?'on':'';
}
function err(m){ document.getElementById('err').textContent = m || ''; }
function b64uToBuf(s){
  const b = s.replace(/-/g,'+').replace(/_/g,'/');
  const bin = atob(b + '='.repeat((4 - b.length % 4) % 4));
  return Uint8Array.from(bin, c=>c.charCodeAt(0)).buffer;
}
function bufToB64u(buf){
  return btoa(String.fromCharCode(...new Uint8Array(buf)))
    .replace(/\+/g,'-').replace(/\//g,'_').replace(/=+$/,'');
}
async function doLogin(){
  err('');
  try{
    const r = await fetch('/auth/login/options', {method:'POST'});
    const j = await r.json();
    if(j.error){ err(j.error); return; }
    const pk = j.options.publicKey;
    pk.challenge = b64uToBuf(pk.challenge);
    if(pk.allowCredentials) pk.allowCredentials.forEach(c => c.id = b64uToBuf(c.id));
    const cred = await navigator.credentials.get({publicKey: pk});
    const out = {id: cred.id, rawId: bufToB64u(cred.rawId), type: cred.type, response: {
      authenticatorData: bufToB64u(cred.response.authenticatorData),
      clientDataJSON: bufToB64u(cred.response.clientDataJSON),
      signature: bufToB64u(cred.response.signature),
      userHandle: cred.response.userHandle ? bufToB64u(cred.response.userHandle) : null}};
    const f = await fetch('/auth/login/finish', {method:'POST', headers:{'Content-Type':'application/json'},
      body: JSON.stringify({id: j.id, credential: out})});
    const fj = await f.json();
    if(f.ok) location = '/'; else err(fj.error || '登录失败');
  }catch(e){ err('失败: ' + e.message); }
}
async function doRegister(){
  err('');
  try{
    const name = document.getElementById('regName').value.trim();
    const code = document.getElementById('regCode').value.trim();
    const r = await fetch('/auth/register/options', {method:'POST', headers:{'Content-Type':'application/json'},
      body: JSON.stringify({name, code})});
    const j = await r.json();
    if(j.error){ err(j.error); return; }
    const pk = j.options.publicKey;
    pk.challenge = b64uToBuf(pk.challenge);
    pk.user.id = b64uToBuf(pk.user.id);
    if(pk.excludeCredentials) pk.excludeCredentials.forEach(c => c.id = b64uToBuf(c.id));
    const cred = await navigator.credentials.create({publicKey: pk});
    const out = {id: cred.id, rawId: bufToB64u(cred.rawId), type: cred.type, response: {
      attestationObject: bufToB64u(cred.response.attestationObject),
      clientDataJSON: bufToB64u(cred.response.clientDataJSON)}};
    const f = await fetch('/auth/register/finish', {method:'POST', headers:{'Content-Type':'application/json'},
      body: JSON.stringify({id: j.id, credential: out})});
    const fj = await f.json();
    if(f.ok) location = '/'; else err(fj.error || '注册失败');
  }catch(e){
    if(e.name === 'InvalidStateError') err('这台设备已经注册过了，点左边的「登录」直接用指纹进入');
    else err('失败: ' + e.message);
  }
}
"#;

/// One-time iPhone setup instructions, shown on login and index pages.
fn setup_help() -> String {
    "<details style=\"margin-top:2em\"><summary>📱 iPhone 首次设置（一次性，装了才能录音）</summary><ol>\
     <li><a href=\"/ca.crt\">点我下载 CA 证书</a></li>\
     <li>设置 → 通用 → VPN与设备管理 → 安装该描述文件</li>\
     <li>设置 → 通用 → 关于本机 → 证书信任设置 → 开启该 CA</li>\
     <li>之后用 <b>https://jins-mac-studio.local</b> 访问（麦克风只在 HTTPS 下可用），可\"添加到主屏幕\"当 app</li>\
     </ol></details>".to_string()
}

fn index_page(cfg: &Config, user: &str, https: bool) -> String {
    let progress = users::progress_by_material(cfg, user);
    let name = user.to_string();

    let mut news = String::new();
    let mut dirs: Vec<PathBuf> = fs::read_dir(cfg.practice_dir.clone())
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    dirs.sort_by(|a, b| b.cmp(a));
    for d in dirs {
        let items_path = d.join("items.json");
        if !items_path.exists() {
            continue;
        }
        let dir_name = d.file_name().unwrap_or_default().to_string_lossy().to_string();
        let v: Value = fs::read_to_string(&items_path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let title = v["title"].as_str().unwrap_or(&dir_name).to_string();
        let total = v["items"].as_array().map(|a| a.len()).unwrap_or(0);
        let material = format!("news-practice/{dir_name}");
        let done = progress.get(&material).map(|v| v.len()).unwrap_or(0);
        news += &format!(
            "<li><div class=row><a href=\"/news-practice/{}/practice.html\">{}</a> <span class=bar>{}</span>\
             <button class=del-more title=\"管理\" onclick=\"this.nextElementSibling.style.display='inline-block';this.style.display='none'\">⋯</button>\
             <button class=del style=\"display:none\" title=\"删除\" onclick=\"delMaterial('{material}')\">🗑</button></div>\
             <div class=meta>{} · {}/{} 完成 · <a href=\"/news-practice/{}/drill.html\">▶ 语音做题</a></div></li>",
            url_encode(&dir_name),
            esc(&title),
            progress_bar(done, total),
            esc(&dir_name),
            done,
            total,
            url_encode(&dir_name),
            material = material
        );
    }
    if news.is_empty() {
        news = "<li class=meta>还没有练习，先跑 `news-drill run &lt;BV号&gt;`</li>".into();
    }

    let list_books = |dir: &Path, url_prefix: &str, material_prefix: &str| -> String {
        let mut out = String::new();
        let mut book_dirs: Vec<PathBuf> = fs::read_dir(dir)
            .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
            .unwrap_or_default();
        book_dirs.sort();
        for d in book_dirs {
            let book_path = d.join("book.json");
            if !book_path.exists() {
                continue;
            }
            let slug = d.file_name().unwrap_or_default().to_string_lossy().to_string();
            let v: Value = fs::read_to_string(&book_path)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            let title = v["title"].as_str().unwrap_or(&slug).to_string();
            let total: usize = v["chapters"]
                .as_array()
                .map(|chs| {
                    chs.iter()
                        .map(|c| c["chunks"].as_array().map(|a| a.len()).unwrap_or(0))
                        .sum()
                })
                .unwrap_or(0);
            let material = format!("{material_prefix}/{slug}");
            let done = progress.get(&material).map(|v| v.len()).unwrap_or(0);
            out += &format!(
                "<li><div class=row><a href=\"/{url_prefix}/{}/book.html\">{}</a> <span class=bar>{}</span>\
                 <button class=del-more title=\"管理\" onclick=\"this.nextElementSibling.style.display='inline-block';this.style.display='none'\">⋯</button>\
                 <button class=del style=\"display:none\" title=\"删除\" onclick=\"delMaterial('{material}')\">🗑</button></div>\
                 <div class=meta>{}/{} 块完成</div></li>",
                url_encode(&slug),
                esc(&title),
                progress_bar(done, total),
                done,
                total,
                material = material
            );
        }
        out
    };
    let mut books = list_books(&cfg.book_dir(), "book-shadowing", "book-shadowing");
    if books.is_empty() {
        books = "<li class=meta>还没有原著，用下方按钮上传 txt/md/epub</li>".into();
    }
    let mut ja_books = list_books(&crate::book::dir_for(cfg, "ja"), "ja/book-shadowing", "ja/book-shadowing");
    if ja_books.is_empty() {
        ja_books = "<li class=meta>还没有日语书，用下方按钮上传（自动识别日语）</li>".into();
    }

    let mut history = String::new();
    for e in users::recent_answers(cfg, user, 5) {
        let play = e
            .recording
            .as_ref()
            .map(|f| {
                format!(
                    " <a href=\"/recordings/{}/{}\" target=\"_blank\">▶</a>",
                    users::dir_name(user),
                    url_encode(f)
                )
            })
            .unwrap_or_default();
        history += &format!(
            "<li><span class=meta>{}</span> {} · <b>{}</b>/100{}</li>",
            esc(&e.ts[..e.ts.len().min(16)]),
            esc(&e.item),
            e.score.unwrap_or(0),
            play
        );
    }
    if history.is_empty() {
        history = "<li class=meta>暂无录音记录</li>".into();
    }

    let logout =
        " · <a href=\"#\" onclick=\"fetch('/api/logout',{method:'POST'}).then(()=>location='/login');return false\">退出</a>".to_string();

    format!(
        "<!DOCTYPE html><html><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>News Drill</title><style>{css}\
         ul{{list-style:none;padding:0}}li{{padding:.5em 0;border-bottom:1px solid var(--border)}}\
         .row{{display:flex;justify-content:space-between;align-items:center;gap:8px}}\
         .row a{{font-weight:600;text-decoration:none}}.bar{{font-size:.8rem;color:var(--muted)}}\
         .warn{{background:#d33;color:#fff;border-radius:8px;padding:.5em .8em;font-size:.9rem}}\
         .del,.del-more{{background:none;border:none;font-size:.85rem;opacity:.35;cursor:pointer;padding:.2em;color:var(--muted)}}\
         .del:hover,.del-more:hover{{opacity:1}}\
         </style></head><body>\
         <script>async function delMaterial(m){{\
           if(!confirm('删除这个练习/这本书及其音频数据？不可恢复')) return;\
           const r = await fetch('/api/materials/delete',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{material:m}})}});\
           const j = await r.json();\
           if(j.ok) location.reload(); else alert(j.error||'删除失败');\
         }};</script>\
         <h1>News Drill {name}</h1>\
         {warn}\
         <div class=row><h2 style=\"margin:.4em 0\">News Practice</h2>\
         <button id=rfnews class=recbtn style=\"width:auto;padding:.3em .9em;font-size:.85rem\" onclick=\"refreshNews()\">⟳ 刷新新闻</button></div>\
         <p id=rfmsg class=meta style=\"min-height:1.2em;margin:.2em 0\"></p>\
         <ul>{news}</ul>\
         <h2>Book Shadowing 原著跟读</h2><ul>{books}</ul>\
         <h2>日本語 Book Shadowing</h2><ul>{ja_books}</ul>\
         <h2>导入新书</h2>\
         <form id=up><input type=file id=f accept=\".txt,.md,.epub\" style=\"margin:.4em 0;width:100%\">\
         <button class=recbtn>上传导入</button></form><p id=upmsg class=meta></p>\
         <h2>最近录音</h2><ul>{history}</ul>\
         {help}\
         <p class=meta>dark mode 跟随系统{logout}</p>\
         <script>const rfBtn=document.getElementById('rfnews'),rfMsg=document.getElementById('rfmsg');\
         let rfSeen=false;\
         async function rfPoll(){{\
           const j=await(await fetch('/api/news/refresh')).json();\
           if(j.running){{rfSeen=true;rfBtn.disabled=true;rfBtn.textContent='抓取中...';\
             rfMsg.textContent=(j.log&&j.log.length)?j.log[j.log.length-1]:'运行中...';\
             setTimeout(rfPoll,3000);}}\
           else{{rfBtn.disabled=false;rfBtn.textContent='⟳ 刷新新闻';\
             if(rfSeen&&j.finished){{rfMsg.textContent=j.finished;\
               if(j.new>0)setTimeout(()=>location.reload(),1500);}}}}\
         }}\
         async function refreshNews(){{rfSeen=true;rfBtn.disabled=true;rfMsg.textContent='开始抓取...';\
           await fetch('/api/news/refresh',{{method:'POST'}});rfPoll();}}\
         rfPoll();\
         document.getElementById('up').onsubmit = async e => {{\
           e.preventDefault();\
           const f = document.getElementById('f').files[0]; if(!f) return;\
           const fd = new FormData(); fd.append('file', f, f.name);\
           const msg = document.getElementById('upmsg');\
           msg.textContent = '导入中（epub 可能要几秒）...';\
           const r = await fetch('/api/books/import', {{method:'POST', body: fd}});\
           const j = await r.json();\
           msg.textContent = j.error ? ('失败: '+j.error) : ('已导入: '+j.slug+' ('+j.lang+')。第 1 章音频正在后台生成，可以关闭页面，过几分钟刷新即可。');\
           if(!j.error) setTimeout(()=>location.reload(), 3000);\
         }};</script></body></html>",
        css = practice::APP_CSS,
        name = if name.is_empty() { name } else { format!("· {name}") },
        warn = if https {
            String::new()
        } else {
            "<p class=warn>当前是 HTTP 访问，麦克风不可用。完成下方设置后请用 https://jins-mac-studio.local 打开。</p>".to_string()
        },
        help = setup_help(),
    )
}

fn progress_bar(done: usize, total: usize) -> String {
    if total == 0 {
        return String::new();
    }
    let filled = done * 10 / total.max(1);
    format!(
        "{}{} {}/{}",
        "█".repeat(filled),
        "░".repeat(10 - filled.min(10)),
        done,
        total
    )
}

// ---------- static files ----------

fn serve_static(root: &Path, req: Request, path: &str, url: &str) -> Result<()> {
    let rel = percent_decode(path);
    // "/ja/..." maps to the 日本語 directory next to the english serve root.
    let (base, rel) = if let Some(rest) = rel.strip_prefix("/ja/") {
        (
            root.parent()
                .map(|p| p.join("日本語"))
                .unwrap_or_else(|| root.to_path_buf()),
            format!("/{rest}"),
        )
    } else {
        (root.to_path_buf(), rel)
    };
    let mut file_path = base;
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        if part == ".." || part.contains('\\') {
            return respond(req, StatusCode(403), "text/plain", b"forbidden".to_vec());
        }
        file_path.push(part);
    }
    if file_path.is_dir() {
        let practice = file_path.join("practice.html");
        if practice.exists() {
            return redirect(req, &format!("{}/practice.html", path.trim_end_matches('/')));
        }
        let book = file_path.join("book.html");
        if book.exists() {
            return redirect(req, &format!("{}/book.html", path.trim_end_matches('/')));
        }
        return respond_html(req, dir_listing(&file_path, path));
    }
    if file_path.is_file() {
        // Serve drill.html dynamically so the voice-drill JS is always the
        // current build, even for materials generated by an older version.
        if file_path.file_name().is_some_and(|n| n == "drill.html") {
            let material = rel
                .trim_end_matches("/drill.html")
                .trim_start_matches('/')
                .to_string();
            let title = fs::read_to_string(file_path.with_file_name("items.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v["title"].as_str().map(String::from))
                .unwrap_or_else(|| material.clone());
            return respond_html(req, crate::drill::drill_html(&material, &title));
        }
        return serve_file(req, &file_path);
    }
    let _ = url;
    respond(req, StatusCode(404), "text/plain", b"not found".to_vec())
}

fn dir_listing(dir: &Path, url: &str) -> String {
    let mut items = String::new();
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    entries.sort_by(|a, b| b.cmp(a));
    for e in entries {
        let name = e.file_name().unwrap_or_default().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let suffix = if e.is_dir() { "/" } else { "" };
        items += &format!(
            "<li><a href=\"{}/{}{}\">{}</a></li>\n",
            url.trim_end_matches('/'),
            url_encode(&name),
            suffix,
            esc(&name)
        );
    }
    format!(
        "<!DOCTYPE html><html><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>Index</title><style>{}</style></head><body><ul>{items}</ul></body></html>",
        practice::APP_CSS
    )
}

fn serve_file(req: Request, path: &Path) -> Result<()> {
    let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mime = match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("srt") | Some("vtt") => "text/plain; charset=utf-8",
        Some("md") => "text/markdown; charset=utf-8",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    };
    let total = data.len();
    let range = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .map(|h| h.value.to_string());
    let mut headers = vec![
        Header::from_bytes("Content-Type", mime).unwrap(),
        Header::from_bytes("Accept-Ranges", "bytes").unwrap(),
    ];
    if let Some((start, end)) = range.and_then(|r| parse_range(&r, total)) {
        let body = data[start..=end].to_vec();
        headers.push(
            Header::from_bytes("Content-Range", format!("bytes {start}-{end}/{total}")).unwrap(),
        );
        respond_with(req, StatusCode(206), headers, body)
    } else {
        respond_with(req, StatusCode(200), headers, data)
    }
}

/// Parse a single "bytes=start-end" / "bytes=start-" range. Returns (start, end-inclusive).
fn parse_range(header: &str, total: usize) -> Option<(usize, usize)> {
    let spec = header.trim().strip_prefix("bytes=")?.split(',').next()?;
    let (a, b) = spec.split_once('-')?;
    let start: usize = a.trim().parse().ok()?;
    let end = if b.trim().is_empty() {
        total.checked_sub(1)?
    } else {
        b.trim().parse::<usize>().ok()?.min(total - 1)
    };
    if start > end || start >= total {
        return None;
    }
    Some((start, end))
}

// ---------- multipart ----------

pub struct Multipart {
    pub fields: HashMap<String, String>,
    pub file: Option<(String, Vec<u8>)>,
}

fn read_body(req: &mut Request) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    req.as_reader()
        .take((MAX_BODY + 1) as u64)
        .read_to_end(&mut body)?;
    if body.len() > MAX_BODY {
        return Err(anyhow!("request body too large"));
    }
    Ok(body)
}

pub fn parse_multipart(content_type: &str, body: &[u8]) -> Result<Multipart> {
    let boundary = content_type
        .split("boundary=")
        .nth(1)
        .map(|b| b.trim().trim_matches('"').to_string())
        .ok_or_else(|| anyhow!("missing multipart boundary"))?;
    let delim = format!("--{boundary}").into_bytes();
    let mut out = Multipart {
        fields: HashMap::new(),
        file: None,
    };
    let mut pos = 0;
    while let Some(start) = find_sub(body, &delim, pos) {
        let part_start = start + delim.len();
        let next = find_sub(body, &delim, part_start).unwrap_or(body.len());
        let part = &body[part_start..next];
        pos = next;
        if part.starts_with(b"--") || part.len() < 4 {
            continue;
        }
        let part = part.strip_prefix(b"\r\n").unwrap_or(part);
        let Some(hb) = find_sub(part, b"\r\n\r\n", 0) else {
            continue;
        };
        let headers = String::from_utf8_lossy(&part[..hb]).to_string();
        let mut content = &part[hb + 4..];
        if content.ends_with(b"\r\n") {
            content = &content[..content.len() - 2];
        }
        let name = header_param(&headers, "name");
        let filename = header_param(&headers, "filename");
        match (name, filename) {
            (Some(_), Some(fname)) => {
                out.file = Some((fname, content.to_vec()));
            }
            (Some(n), None) => {
                out.fields.insert(n, String::from_utf8_lossy(content).to_string());
            }
            _ => {}
        }
    }
    Ok(out)
}

fn header_param(headers: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let idx = headers.find(&needle)? + needle.len();
    let rest = &headers[idx..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn find_sub(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() || from > haystack.len() - needle.len() {
        return None;
    }
    (from..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

// ---------- response helpers ----------

fn respond(req: Request, status: StatusCode, content_type: &str, body: Vec<u8>) -> Result<()> {
    respond_with(
        req,
        status,
        vec![Header::from_bytes("Content-Type", content_type).unwrap()],
        body,
    )
}

fn respond_json(req: Request, status: StatusCode, v: Value) -> Result<()> {
    respond(
        req,
        status,
        "application/json; charset=utf-8",
        v.to_string().into_bytes(),
    )
}

fn respond_html(req: Request, html: String) -> Result<()> {
    respond(req, StatusCode(200), "text/html; charset=utf-8", html.into_bytes())
}

fn redirect(req: Request, location: &str) -> Result<()> {
    respond_with(
        req,
        StatusCode(302),
        vec![
            Header::from_bytes("Location", location).unwrap(),
            Header::from_bytes("Content-Type", "text/plain").unwrap(),
        ],
        b"redirect".to_vec(),
    )
}

fn respond_with(req: Request, status: StatusCode, headers: Vec<Header>, body: Vec<u8>) -> Result<()> {
    let mut resp = Response::from_data(body).with_status_code(status);
    for h in headers {
        resp.add_header(h);
    }
    req.respond(resp)?;
    Ok(())
}

// ---------- encoding helpers ----------

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn qparam(url: &str, key: &str) -> Option<String> {
    let query = url.split('?').nth(1)?.split('#').next()?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(percent_decode(&v.replace('+', " ")));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_range("bytes=950-2000", 1000), Some((950, 999)));
        assert_eq!(parse_range("bytes=2000-", 1000), None);
    }

    #[test]
    fn decode_encode_roundtrip() {
        let s = "2026-10-31-BV18Yx66AEAj 财经";
        assert_eq!(percent_decode(&url_encode(s)), s);
    }

    #[test]
    fn parses_query_params() {
        assert_eq!(
            qparam("/api/tts?text=hello%20world&x=1", "text"),
            Some("hello world".into())
        );
        assert_eq!(qparam("/api/tts?a=b", "text"), None);
    }

    #[test]
    fn parses_multipart_body() {
        let boundary = "TESTBOUNDARY";
        let body = b"--TESTBOUNDARY\r\nContent-Disposition: form-data; name=\"material\"\r\n\r\nnews-practice/x\r\n--TESTBOUNDARY\r\nContent-Disposition: form-data; name=\"item\"\r\n\r\nt1-listen\r\n--TESTBOUNDARY\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.m4a\"\r\nContent-Type: audio/mp4\r\n\r\n\x00\x01\x02BINARY\r\n--TESTBOUNDARY--\r\n";
        let mp = parse_multipart(&format!("multipart/form-data; boundary={boundary}"), body).unwrap();
        assert_eq!(mp.fields.get("material").unwrap(), "news-practice/x");
        assert_eq!(mp.fields.get("item").unwrap(), "t1-listen");
        let (name, data) = mp.file.unwrap();
        assert_eq!(name, "a.m4a");
        assert_eq!(data, b"\x00\x01\x02BINARY");
    }
}
