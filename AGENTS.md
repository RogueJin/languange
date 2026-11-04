# 语言学习助手指导

本文件指导 AI 如何协助用户进行多语言学习、记录对话并安排复习。

## 核心目标
通过日常对话练习语言，记录错误和重点，基于间隔重复原理安排复习。

## 仓库布局
- `learning_guide/` — 所有语言学习内容（对话记录、错误、复习计划）
- `news-drill/` — Rust CLI 工具：从 bilibili 下载英语新闻视频，转写、按话题切分并生成练习材料（输出到 `learning_guide/english/news-practice/`）

## 工作流

### 1. 对话分类存储
每次对话结束后，将内容按语言存入对应目录：

- **英语对话** → `learning_guide/english/conversations/YYYY-MM-DD.md`
- **日语对话** → `learning_guide/日本語/conversations/YYYY-MM-DD.md`
- **其他语言** → 在 `learning_guide/` 下创建对应语言目录并按相同结构存储

文件内容格式：
```markdown
# YYYY-MM-DD 对话记录

## 主题
[简要描述对话主题]

## 对话内容
[对话原文或摘要]

## 新学词汇/表达
- word: 释义、例句
- 単語: 意味、例文

## 语法要点
- [重点语法说明]

## 错误与纠正
- ❌ 错误表达 → ✅ 正确表达（说明原因）
```

### 2. 错误记录（Mistakes）
当用户出现错误时，在对应语言目录下记录：

**路径**：`learning_guide/<language>/mistakes/<category>-<description>.md`

例如：
- `learning_guide/english/mistakes/tenses-past-perfect.md`
- `learning_guide/日本語/mistakes/particles-wa-ga.md`

每个错误文件格式：
```markdown
# [错误类型标题]

## 错误记录
- **错误**：❌ ...
- **正确**：✅ ...
- **说明**：为什么错，如何记忆

## 复习记录
| 日期 | 结果 | 备注 |
|------|------|------|
| 2026-05-04 | ❌ 做错 | 需要更多复习 |
| 2026-05-05 | ✅ 做对 | 间隔延长 |
```

### 3. 复习调度（艾宾浩斯遗忘曲线）
在 `learning_guide/<language>/review-schedule.md` 中维护复习计划，采用艾宾浩斯遗忘曲线周期：

| 复习次数 | 间隔时间 |
|---------|---------|
| 复习1 | 学习后1天 |
| 复习2 | 学习后2天 |
| 复习3 | 学习后4天 |
| 复习4 | 学习后7天 |
| 复习5 | 学习后15天 |
| 复习6 | 学习后30天 |

复习规则：
1. 每次会话开始时，检查 `review-schedule.md` 中当天到期的复习项
2. 复习时答错 → 重置该知识点的复习周期（从复习1重新开始）
3. 连续6次复习答对 → 该知识点视为已掌握，可归档到 `mistakes/archived/`

### 4. 每日主动复习
每次会话开始时，AI 应：
1. 检查各语言的 `review-schedule.md` 中当天需要复习的项目
2. 向用户提出 1–3 个针对性复习问题（优先 🔴，其次 🟡）
3. 根据回答更新对应 `mistakes/*.md` 的复习记录
4. 更新 `review-schedule.md`

### 5. 新闻练习材料（news-drill）
使用 `news-drill` CLI 从 bilibili 英语新闻视频生成练习：

```bash
news-drill run <bilibili-url-or-BV号>   # 下载 → 转写 → 话题切分 → 生成练习
news-drill daily                        # 抓取旺财英语最新 BBC新闻/财经新闻，去重后自动跑全流程
news-drill schedule --time 07:30        # 安装 launchd 每日任务（已安装，日志 data/logs/daily.log）
```

- `daily` 通过 Playwright 抓 bilibili 搜索页（空间 API 有风控），搜索按发布时间倒序（`order=pubdate`），**每个节目（关键词）每天只取最新一期**，绝不回填旧集；`data/<bvid>/meta.json` 存在即跳过（去重），bilibili 发布时间超过 `daily_max_age_days`（默认 3 天）的旧新闻跳过并写 `data/<bvid>/skipped.json` 永久忽略；处理失败会删掉 meta.json 让下次重试。UP 主/关键词/每次最多处理数在 `config.toml` 的 `daily_mid`/`daily_keywords`/`daily_max`
- **bilibili 风控注意**：① 搜索页 UP 主链接可能带语言段（`space.bilibili.com/zh-Hans/<mid>`），scraper 正则按「最后一个数字段」提取 mid；② view/playurl API 对**完全没有 cookie 的请求**返回"出错啦" HTML 页而非 JSON——`bilibili::client` 已加 cookie jar 并先访问首页拿匿名 buvid3，SESSDATA（如配置）也走 jar 注入
- 转写与话题切分由本地 omlx 服务完成（`http://127.0.0.1:4000/v1`，模型见 `news-drill/config.toml`）
- 逐句边界：LLM 只负责把 whisper 呼吸段重组为自然句（`data/<bvid>/sentences.json`，格式 `[start, end, text]`）；起止时间**不信任 LLM**，由 `segment::align_to_transcript` 逐词对齐回 whisper 段边界（以句中首个实词为锚点尝试所有出现位置，贪心匹配取命中最多者，≥60% 命中才采纳，否则 end==start 退化为"下一句起点"估算）。改动句子逻辑后需删除 `data/<bvid>/sentences.json` 和练习目录的 `clips/sent`、`clips/chunks` 再重跑 `practice`（音频按文件名缓存，不会自动重切）
- **题量控制**（`config.toml` 的 `[practice]`，默认精简到每天可完成）：`max_chunks=3`（每话题最多 3 个 Part）、`shadow_per_chunk=2`（跟读只选关键词丰富、长度适中的句子，不再逐句全做）、`vocab_items=2`、`dictation_per_chunk=1`
- 生成的练习存入 `learning_guide/english/news-practice/<YYYY-MM-DD>-<bvid>/`（一个视频一个目录，自包含）：
  - `clips/NN-<topic>.mp3` + 同名 `.srt` 字幕（时间戳已重置到 clip 起点）；`clips/sent/` 逐句音频（跟读用）；`clips/chunks/` 分块音频
  - `full.srt` 全片字幕；`data/<bvid>/enrich.json` 缓存每话题的目标语言（高级词/词组/转折词+话题讨论题，LLM 提取，LLM 不可用时有回退）
- 练习结构（总分结构 + 三遍法：gist → 分块精练 → 输出）：
  1. **Headlines Brief（总）只做 gist 练习**：① 按听到的顺序点新闻排序（页面交互）② Blind Summary 一句话总结（录音）
  2. **每个话题（分）**：🎯 Target Language 面板（高级词汇表/常用词组/转折连接词，全部可点按发音）→ 目标词造句 → 拆成 ≤3 个 Part，每 Part 有编号步骤标题（① Bullets 说要点 → ② Shadowing 精选句跟读（每句自带原音，3 次尝试槽各显成绩）→ ③ 交互式 Dictation 听写填空即时判对错）→ 最后 Retell（要求用上目标语言）→ Discussion 2 轮（第 2 轮由 `/api/discuss/followup` 根据你的回答现场追问，问题严格出自本话题文本）
- 页面顶部/右侧有导航菜单（手机为顶部吸顶 chips，≥1150px 宽屏为右侧悬浮栏）：按话题跳转（含 🎯/P1..Pn/🗣/💬 子锚点）、滚动高亮当前位置、实时显示每话题和总进度 done/total
- 完成的题目标题变绿并加 ✅；练习集自动登记到 `learning_guide/english/review-schedule.md`，按艾宾浩斯周期复习

### 6. 跟读原著（book shadowing）

```bash
news-drill book import <file.txt|md|epub> [--title 标题]   # 分章 → 分句 → 组块（自动识别日/英）
news-drill book tts <slug> [--chapter N | --all]           # omlx TTS 生成逐块音频（默认只第1章）
news-drill book enrich <slug> [--force]                    # LLM 生成每章练习（缓存 enrich.json）
```

- 也可以在 Web 首页「导入新书」直接上传 txt/md/epub（iPhone 可操作），日语书自动识别（按 。！？分句、按字符组块、用 `tts_voice_ja` 音色）；导入后第 1 章音频和章节练习都在后台自动生成
- epub 清洗规则：跳过 `<head>`（防 `<title>` 书名泄漏进正文）和 `<rt>`/`<rp>`（防 ruby 读音混进原文，如"清きよ瀬せ"）；每章正文开头的章节标题前缀会被剥离（`strip_title_prefix`）。**修改清洗逻辑后必须重新导入**（同标题→同 slug 覆盖 book.json），并删除旧 `audio/`、`enrich.json`、`analysis/`、`items.json` 再重跑 tts/enrich（否则旧音频/练习与新文本不一致）
- 输出：英语书 → `learning_guide/english/book-shadowing/<slug>/`；日语书 → `learning_guide/日本語/book-shadowing/<slug>/`（Web 上路径为 `/ja/book-shadowing/...`）
- 每块 = 音频 + 可折叠原文 + 录音打分（日语按字符 diff 打分）+ **🔍 单词·语法按钮**（LLM 就地分析该段重点词（读音/词性/中文意思）和语法句型，首次约 20 秒、之后走 `analysis/<chunk>.json` 缓存秒开）
- **出题语言原则**：题目指令永远使用内容语言——英语材料全英文出题，日语材料全日语出题（题目和参考提纲带注音 ruby，可点字显示读音）；中文只出现在释义/讲解里，绝不出现在任务指令里
- **本章练习**（`book enrich` 生成，Web 导入自动后台跑）：每章末尾有
  - 📝 重点词汇表 + 语法句型（LLM 从本章原文提取，带中文释义和例句，全部可点按发音）
  - ✏️ 目标词造句、句型造句（录音打分：是否用上了目标词/句型 + LLM 反馈）
  - 📖 用自己的话讲本章故事（故事梗概提纲 + 目标词 chips，录音后按关键词覆盖打分 + 结构化反馈）
  - 练习题目存在书目录的 `items.json`（跟读 chunk 仍走 book.json）

### 7. Web 练习（iPhone）

```bash
news-drill serve --port 8080
```

- **HTTPS（录音必需）**：两条入口都反代到 `news-drill serve :8080`（Caddyfile 在 `~/Library/Application Support/CompanyOS/deploy/Caddyfile`）：
  - 局域网：`https://jins-mac-studio.local`（Caddy 自签 CA，iPhone 首次需装证书：登录页/首页有四步说明）
  - Tailscale（外网）：`https://jins-mac-studio.tail35b462.ts.net`（Let's Encrypt 正式证书，免装 CA；证书在 `news-drill/deploy/`，每月 1 号 launchd 自动续期 `com.jin.news-drill-cert-renew`）
- **登录（Passkey / WebAuthn）**：指纹或面容登录，无需记任何访问码。**passkey 按域名绑定**，每个域名第一次用都要「注册新设备」一次（名字都填 `jinn` 则共享记录）。注册码在 `news-drill serve` 启动输出或 `data/auth/setup-code`，服务器只存公钥（`data/auth/passkeys.json`），会话 30 天
- **训练记录**：按注册时填的名字存 `news-drill/data/users/<名字>/records.jsonl`；同一人多台设备注册时填同一个名字即可共享记录
- **页面功能**：dark mode（跟随系统）、每题录音按钮（whisper 转写 → 词级 diff / 关键词覆盖打分 → LLM 结构化反馈：内容覆盖/目标语言运用/语法纠错/地道示范；跟读题还有逐词音标纠正 + 语速对比 wpm）、done 后标题变绿 ✅ 且**题目自动折叠**（点标题可展开/收起）、进度条、"继续上次"断点续做、跟读 3 次尝试槽（刷新后保留）
- **语音做题**：每个视频的 `drill.html`（serve 动态生成，始终用最新 JS），点「开始做题」后全程语音引导：开场白（"Here is the ... practice"）→ 每话题先播放原声 clip → TTS 播报题目 → 叮一声开始录音（4 秒没说话自动结束，结束时嘟一声提示，或点按钮手动结束）→ 播报分数、遗漏词/关键词和 LLM 反馈 → **语音询问是否重做本题**（说 yes 重做 / 说 no 或 3 秒不说话进入下一题，最多重做 5 次；确认语音走 `POST /api/listen` 临时转写，不落盘不记录）→ 下一题，结束播报平均分
- **首页** `https://jins-mac-studio.local/`：News Practice（带「⟳ 刷新新闻」按钮：后台跑 `daily` 全流程，`POST/GET /api/news/refresh` 查询进度，完成后自动刷新列表；同一时间只跑一个，可关页面）/ Book Shadowing 两个分区 + 最近录音记录

## 分语言训练重点

### English
- **核心目标**：能够用英语清晰、有逻辑地描述复杂事件，并能进行深度思考与分析
- **训练路径**：复述新闻 → 描述个人经历 → 观点论证
- **每次练习结构**：
  1. 阅读/复述材料
  2. **逻辑清晰问题**：检查叙事是否清楚（时间线、因果关系、信息组织）
  3. **深度思考问题**：挖掘深层原因、反思隐含假设、推演影响或考虑反方观点
- **重点关注**：逻辑组织、连接词使用、简化表达、时态一致性、批判性思维
- **详见**：`learning_guide/english/learning-goals.md`

### 日本語
- **当前阶段**：零基础入门（N5-N4 语法框架搭建）
- **近期目标**：3-6 个月后可尝试 NHK News Web Easy
- **重点关注**：动词变形、助词使用、疑问句结构、基础寒暄语

## 目录结构
```
learning_guide/
├── english/
│   ├── conversations/       # 每日对话记录
│   ├── mistakes/           # 错误记录
│   ├── news-practice/      # news-drill 生成的新闻练习（practice.md/html + drill.html + clips + items.json）
│   ├── book-shadowing/     # 原著跟读（book.json + audio/ + book.html）
│   ├── learning-goals.md   # 学习目标
│   └── review-schedule.md  # 复习计划
└── 日本語/
    ├── conversations/      # 每日对话记录
    ├── mistakes/          # 错误记录
    └── review-schedule.md # 复习计划

news-drill/                 # Rust CLI：bilibili 新闻下载、练习生成、原著跟读、Web 服务
├── src/
├── data/                  # 下载的音频、转写、切片、TTS 缓存、用户记录（不入库）
│   └── users/<访问码>/    # records.jsonl + recordings/
├── deploy/ca.crt          # iPhone 首次信任用的 CA 证书
└── config.toml            # omlx / bilibili / [users] 配置
```

## 执行原则
- **及时记录**：对话中发现错误立即记录，不要等结束后再整理。
- **简洁聚焦**：错误记录只保留关键信息，避免冗长。
- **用户驱动**：复习节奏可根据用户时间调整，但原则上说错的必须多复习。
- **正面反馈**：答对时给予肯定，答错时说明原因并鼓励。
