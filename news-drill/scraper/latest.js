// List a bilibili uploader's latest videos matching keywords, via the public
// search page (the space API is risk-controlled and needs login).
// Usage: node latest.js <mid> [keyword1,keyword2] [pages]
// Prints a JSON array [{bvid, mid, owner, title}] on stdout.
const { chromium } = require('playwright-core');

(async () => {
  const mid = process.argv[2] || '62213579';
  const keywords = (process.argv[3] || 'BBC新闻,BBC财经新闻').split(',');
  const pages = parseInt(process.argv[4] || '2', 10);

  const browser = await chromium.launch({
    executablePath: '/Applications/Chromium.app/Contents/MacOS/Chromium',
    headless: true,
  });
  const ctx = await browser.newContext({
    userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36',
    locale: 'zh-CN',
  });
  const page = await ctx.newPage();
  const all = [];
  for (const keyword of keywords) {
    for (let p = 1; p <= pages; p++) {
      // order=pubdate: newest uploads first, so the first hit per keyword is
      // the latest episode of that show.
      await page.goto(`https://search.bilibili.com/video?keyword=${encodeURIComponent(keyword)}&order=pubdate&page=${p}`, { waitUntil: 'domcontentloaded', timeout: 90000 });
      await page.waitForTimeout(3500);
      const items = await page.evaluate(() => {
        const out = [];
        document.querySelectorAll('div.bili-video-card').forEach(card => {
          const links = [...card.querySelectorAll('a[href*="/video/BV"]')];
          const titleA = links.sort((a, b) => b.textContent.trim().length - a.textContent.trim().length)[0];
          if (!titleA) return;
          const m = (titleA.getAttribute('href') || '').match(/BV[0-9A-Za-z]{10}/);
          const up = card.querySelector('a.bili-video-card__info--owner');
          // Space URLs may carry a locale segment: //space.bilibili.com/zh-Hans/62213579
          const ownerMid = up ? (up.getAttribute('href').match(/space\.bilibili\.com\/(?:[^/?]+\/)*?(\d+)/) || [])[1] : null;
          const owner = up ? up.textContent.trim().replace(/\s+/g, ' ') : '';
          const title = titleA.textContent.trim().replace(/\s+/g, ' ');
          if (m && title) out.push({ bvid: m[0], mid: ownerMid, owner, title });
        });
        return out;
      });
      console.error(`${keyword} page ${p}: ${items.length} cards`);
      items.forEach(it => { it.keyword = keyword; });
      all.push(...items);
      if (items.length === 0) break;
    }
  }
  const uniq = [...new Map(all.map(v => [v.bvid, v])).values()];
  console.log(JSON.stringify(uniq.filter(v => v.mid === mid)));
  await browser.close();
})().catch(e => { console.error(e.message); process.exit(1); });
