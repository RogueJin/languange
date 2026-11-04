use crate::practice;

/// Hands-free voice drill page: one tap starts a TTS-narrated run through all
/// speaking exercises; answers are recorded automatically (silence detection)
/// and scored, feedback is spoken back. No screen interaction needed.
pub fn drill_html(material: &str, title: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=en><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>Voice Drill</title><style>{css}\
         #start{{font-size:1.4rem;padding:.8em 2em;border-radius:14px;border:none;background:var(--accent);color:#fff;width:100%;margin:1em 0}}\
         #start:disabled{{opacity:.5}}#status{{font-size:1.1rem;margin:1em 0;min-height:1.6em}}\
         #log div{{background:var(--card);border-radius:8px;padding:.6em .8em;margin:.4em 0;font-size:.9rem}}\
         .pulse{{animation:p 1.2s infinite}}@keyframes p{{50%{{opacity:.4}}}}\
         </style></head><body>\
         <h1>🎧 Voice Drill</h1><p class=meta>{title} · <a href=\"/\">← 首页</a></p>\
         <button id=start>▶ 开始做题</button>\
         <div id=status>戴上耳机，点开始后就不用看手机了</div>\
         <div id=log></div>\
         <script>window.__MATERIAL={material};</script>\
         <script>{js}</script></body></html>",
        css = practice::APP_CSS,
        title = esc(title),
        material = serde_json::to_string(material).unwrap_or_else(|_| "\"\"".into()),
        js = DRILL_JS
    )
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

const DRILL_JS: &str = r#"
const M = window.__MATERIAL;
const startBtn = document.getElementById('start');
const statusEl = document.getElementById('status');
const logEl = document.getElementById('log');
let stream = null, running = false, stopRec = false, player = null;

function status(t, pulse){ statusEl.textContent = t; statusEl.className = pulse ? 'pulse' : ''; }
function escHtml(s){ const d=document.createElement('div'); d.textContent=s; return d.innerHTML; }
function log(html){ const d=document.createElement('div'); d.innerHTML=html; logEl.prepend(d); }

// iOS Safari only lets a media element play sound after it has been "engaged"
// by a user gesture — so one shared <audio> is unlocked inside the button tap
// and reused for every prompt/clip. New Audio() per play gets blocked.
function unlockPlayer(){
  player = new Audio();
  player.src = '/api/tts?text=' + encodeURIComponent('Starting.') + '&cb=' + Date.now();
  player.play().catch(()=>{});
}

function playUrl(url, rate){
  return new Promise(res=>{
    if(!player) player = new Audio();
    player.pause();
    player.onended = res; player.onerror = res;
    player.src = url;
    player.playbackRate = rate || 1;
    player.load();
    player.play().catch(e => {
      log('⚠️ 播放被拦截（' + escHtml(e.message || '') + '），点一下屏幕再继续');
      res();
    });
  });
}

const CB = '&cb=' + Date.now();  // bypass stale browser-cached TTS audio
async function speak(text){
  await playUrl('/api/tts?text=' + encodeURIComponent(text) + CB, 1);
}

function tone(freq, dur, vol){
  try{
    const ctx = new (window.AudioContext || window.webkitAudioContext)();
    const o = ctx.createOscillator(), g = ctx.createGain();
    o.connect(g); g.connect(ctx.destination);
    o.frequency.value = freq; g.gain.value = vol;
    g.gain.exponentialRampToValueAtTime(0.001, ctx.currentTime + dur);
    o.start(); o.stop(ctx.currentTime + dur);
    o.onended = () => ctx.close().catch(()=>{});
  }catch(e){}
}
function ding(){ tone(880, 0.4, 0.3); }   // recording starts
function beep(){ tone(392, 0.28, 0.35); } // recording ended ("嘟")

function savedRate(){ return parseFloat(localStorage.getItem('nd_rate') || '1'); }

// Records until `silenceMs` of quiet after speech, `armMs` with no speech at
// all (0 = wait forever), or `maxMs` total. Beeps when recording ends.
// Returns {blob, spoke}.
async function recordAnswer(opts){
  opts = opts || {};
  const maxMs = opts.maxMs || 120000;
  const silenceMs = opts.silenceMs || 4000;
  const armMs = opts.armMs || 0;
  const chunks = [];
  const rec = new MediaRecorder(stream);
  rec.ondataavailable = e => chunks.push(e.data);
  const stopped = new Promise(res => rec.onstop = () => res(new Blob(chunks, {type: rec.mimeType || 'audio/mp4'})));
  rec.start(250);
  ding();
  const ctx = new (window.AudioContext || window.webkitAudioContext)();
  const src = ctx.createMediaStreamSource(stream);
  const an = ctx.createAnalyser(); an.fftSize = 2048; src.connect(an);
  const buf = new Float32Array(an.fftSize);
  let speechSeen = false, silenceStart = 0; const t0 = Date.now();
  stopRec = false;
  startBtn.textContent = '⏹ 说完了点这里';
  await new Promise(done => {
    const iv = setInterval(() => {
      if(!running || stopRec){ clearInterval(iv); done(); return; }
      an.getFloatTimeDomainData(buf);
      let rms = 0; for(const v of buf) rms += v*v; rms = Math.sqrt(rms/buf.length);
      const now = Date.now();
      if(rms > 0.02){ speechSeen = true; silenceStart = 0; }
      else if(speechSeen){
        if(!silenceStart) silenceStart = now;
        if(now - silenceStart > silenceMs){ clearInterval(iv); done(); }
      }else if(armMs && now - t0 > armMs){ clearInterval(iv); done(); }
      if(now - t0 > maxMs){ clearInterval(iv); done(); }
    }, 200);
  });
  if(rec.state === 'recording') rec.stop();
  beep();
  await ctx.close().catch(()=>{});
  startBtn.textContent = '⏹ 停止本轮';
  const blob = await stopped;
  return {blob, spoke: speechSeen};
}

// Transcribe a short voice answer (retry confirmation) — nothing is saved.
async function listenText(blob){
  try{
    const fd = new FormData();
    fd.append('file', blob, 'a.m4a');
    const r = await (await fetch('/api/listen', {method:'POST', body: fd})).json();
    return (r.text || '').toLowerCase();
  }catch(e){ return ''; }
}

const NO_RE = /\b(no|nope|nah|skip|next|continue|move on|pass)\b|不|不要|别|继续|下一个|跳过/;

// Ask "try again?" and listen briefly. Default: silence → move on; any
// answer that isn't a clear "no" → redo (per drill design).
async function askRetry(){
  await speak('Do you want to try this one again? Say yes to retry, or stay silent to move on.');
  status('🎙 说 yes 重做本题；3 秒不说话自动进入下一题', true);
  const ans = await recordAnswer({maxMs: 8000, silenceMs: 1200, armMs: 3000});
  if(!running) return false;
  if(!ans.spoke) return false;
  status('识别中...');
  const text = await listenText(ans.blob);
  log('🗣 重做确认: "' + escHtml(text || '(没听清)') + '"');
  if(!text.trim()) return false;      // said something but ASR got nothing → move on
  return !NO_RE.test(text);
}

async function run(){
  running = true; startBtn.textContent = '⏹ 停止本轮';
  try{
    stream = await navigator.mediaDevices.getUserMedia({audio: true});
  }catch(e){
    status('无法使用麦克风（需要 HTTPS 打开）', false); running = false; startBtn.textContent = '▶ 开始做题'; return;
  }
  status('加载题目...');
  let title = '', items = [];
  try{
    const j = await (await fetch('/api/drill/items?material='+encodeURIComponent(M))).json();
    items = j.items || []; title = j.title || 'this';
  }catch(e){}
  if(!items.length){ status('没有题目', false); running = false; startBtn.textContent = '▶ 开始做题'; return; }
  const topics = [...new Set(items.map(i=>i.topic))].length;
  await speak('Here is the ' + title + ' practice. ' + topics + ' topics, ' + items.length + ' exercises. Let us start.');
  let n = 0, curTopic = 0, scores = [];
  for(const it of items){
    if(!running) break;
    n++;
    if(it.topic !== curTopic){
      curTopic = it.topic;
      await speak('Topic ' + curTopic + ': ' + it.topic_title + '. First, listen to the audio.');
      status('(' + n + '/' + items.length + ') ▶ 播放话题音频...', true);
      if(it.clip) await playUrl('/' + M + '/' + it.clip, savedRate());
    }
    status('(' + n + '/' + items.length + ') ' + it.exercise, false);
    let attempts = 0;
    while(running){
      attempts++;
      await speak(it.tts_text);
      // Original audio for this item (sentence/chunk) — shadowing needs it.
      if(it.audio && running) await playUrl('/' + M + '/' + it.audio, savedRate());
      status('(' + n + '/' + items.length + ') 🎙 录音中...（4 秒没说话自动结束）', true);
      const ans = await recordAnswer({});
      if(!running) break;
      if(!ans.spoke){ log('<b>'+escHtml(it.id)+'</b> 没听到声音，跳过'); break; }
      status('评分中...');
      const fd = new FormData();
      fd.append('material', M); fd.append('item', it.id); fd.append('file', ans.blob, 'a.m4a');
      try{
        const r = await (await fetch('/api/answer', {method:'POST', body: fd})).json();
        if(r.error){ log('<b>'+escHtml(it.id)+'</b> 错误: '+escHtml(r.error)); break; }
        scores.push(r.score);
        let h = '<b>'+escHtml(it.id)+'</b> · <b>'+r.score+'</b>/100';
        if(attempts > 1) h += ' · 第' + attempts + '次尝试';
        if(r.missed && r.missed.length) h += '<br>Missed: '+escHtml(r.missed.join(', '));
        if(r.keywords_missing && r.keywords_missing.length) h += '<br>Missing keywords: '+escHtml(r.keywords_missing.join(', '));
        if(r.feedback) h += '<br>'+escHtml(r.feedback);
        log(h);
        let fb = 'Score ' + r.score + '.';
        if(r.missed && r.missed.length) fb += ' You missed: ' + r.missed.slice(0,5).join(', ') + '.';
        if(r.keywords_missing && r.keywords_missing.length) fb += ' You missed these keywords: ' + r.keywords_missing.join(', ') + '.';
        if(r.near_misses && r.near_misses.length) fb += ' Careful, close but not correct: ' + r.near_misses.slice(0,3).join(', ') + '.';
        if(r.feedback) fb += ' ' + r.feedback;
        await speak(fb);
        if(!running) break;
        if(attempts >= 5){ await speak('Let us move on.'); break; }
        status('(' + n + '/' + items.length + ') ' + it.exercise, false);
        if(!(await askRetry())) break;
        await speak('OK, once more.');
      }catch(e){ log('<b>'+escHtml(it.id)+'</b> 上传失败'); break; }
    }
  }
  if(running){
    const avg = scores.length ? Math.round(scores.reduce((a,b)=>a+b,0)/scores.length) : 0;
    await speak('All done. Average score ' + avg + '. Great job!');
    status('完成！平均分 ' + avg);
  }
  stop();
}

function stop(){
  running = false; stopRec = true;
  if(player){ player.pause(); }
  if(stream) stream.getTracks().forEach(t=>t.stop());
  startBtn.textContent = '▶ 开始做题';
  if(!statusEl.textContent.startsWith('完成')) status('结束。点按钮再来一轮。');
}
startBtn.onclick = () => {
  if(!running){
    unlockPlayer();   // must happen inside the tap gesture (iOS audio policy)
    ding();
    run();
  }
  else { stopRec = true; if(startBtn.textContent === '⏹ 停止本轮'){ stop(); } }
};
"#;
