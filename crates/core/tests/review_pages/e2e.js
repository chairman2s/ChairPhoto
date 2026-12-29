// The phone and TV pages of a living-room review, driven in a real browser against the
// real server (the `review_room` example on loopback). Run by hand; see
// docs/living-room-review.md, "Trying it".
//
//   node e2e.js <review_room binary> <scratch dir> <shots dir> <photo>...
//
// Needs `playwright` (and, to read the QR code, `jsqr` and `pngjs`) on NODE_PATH.
const { chromium } = require('playwright');
const { spawn } = require('child_process');
const fs = require('fs');
const path = require('path');
const assert = require('assert');

const [bin, within, shots, ...photos] = process.argv.slice(2);
// The catalog goes into a folder of this run's own inside the one named, and only that is
// removed afterwards: whatever else is in the folders named stays as it is.
fs.mkdirSync(within, { recursive: true });
const scratch = fs.mkdtempSync(path.join(within, 'review-e2e-'));
process.on('exit', () => fs.rmSync(scratch, { recursive: true, force: true }));

function room() {
  const child = spawn(bin, [scratch, ...photos], { stdio: ['pipe', 'pipe', 'inherit'] });
  let buffer = '';
  const lines = [];
  const waiting = [];
  child.stdout.on('data', (d) => {
    buffer += d;
    let at;
    while ((at = buffer.indexOf('\n')) >= 0) {
      const line = buffer.slice(0, at);
      buffer = buffer.slice(at + 1);
      const w = waiting.shift();
      if (w) w(line); else lines.push(line);
    }
  });
  return {
    say: (text) => child.stdin.write(text + '\n'),
    line: () => new Promise((done) => (lines.length ? done(lines.shift()) : waiting.push(done))),
    stop: () => child.kill(),
  };
}

async function main() {
  fs.mkdirSync(shots, { recursive: true });
  const owner = room();
  assert.match(await owner.line(), /^READY /);
  // The first photo is the quartet: its four faces, and two tags the owner gave.
  for (const box of ['0.225 0.32 0.063 0.068', '0.36 0.33 0.058 0.068', '0.53 0.35 0.058 0.068', '0.663 0.335 0.06 0.072']) owner.say(`faces 0 ${box}`);
  owner.say('tag 0 Music');
  owner.say('tag 1 Still-life');
  owner.say('stars 2 3');
  owner.say('start Christmas at the cabin');
  const guestUrl = (await owner.line()).replace(/^GUEST /, '');
  const tvUrl = (await owner.line()).replace(/^TV /, '');
  assert.match(guestUrl, /^http:\/\/127\.0\.0\.1:\d+\/r\/[0-9a-f]{32}\/$/);

  const browser = await chromium.launch();
  const problems = [];
  const watch = (page, who) => {
    page.on('pageerror', (e) => problems.push(`${who}: ${e.message}`));
    page.on('console', (m) => m.type() === 'error' && !/Failed to load resource/.test(m.text()) && problems.push(`${who}: ${m.text()}`));
    page.on('request', (r) => !r.url().startsWith(new URL(guestUrl).origin) && problems.push(`${who} asked for ${r.url()}`));
  };
  const shot = (page, name) => page.screenshot({ path: path.join(shots, name + '.png') });

  // ── The TV: the QR code, large ──
  const tvContext = await browser.newContext({ viewport: { width: 1920, height: 1080 } });
  const tv = await tvContext.newPage();
  watch(tv, 'tv');
  await tv.goto(tvUrl);
  await tv.waitForSelector('#lobby:not([hidden]) #qr');
  await tv.waitForFunction(() => { const i = document.querySelector('#qr'); return i.complete && i.naturalWidth > 0; });
  await shot(tv, 'tv-1-lobby');
  // The code on the TV really is the guests' address.
  try {
    const jsqr = require('jsqr');
    const { PNG } = require('pngjs');
    const png = PNG.sync.read(Buffer.from(await (await tvContext.request.get(tvUrl + '/qr.png')).body()));
    const read = jsqr(new Uint8ClampedArray(png.data), png.width, png.height);
    assert.strictEqual(read && read.data, guestUrl, 'the QR code says the guests\' address');
    const onScreen = PNG.sync.read(await tv.locator('#qrcard').screenshot());
    const seen = jsqr(new Uint8ClampedArray(onScreen.data), onScreen.width, onScreen.height);
    assert.strictEqual(seen && seen.data, guestUrl, 'and it reads off the TV screen');
    console.log('QR ok');
  } catch (e) {
    if (e.code !== 'MODULE_NOT_FOUND') throw e;
    console.log('SKIPPED: reading the QR code — jsqr/pngjs are not installed');
  }

  // ── Two phones join ──
  const phone = async (name) => {
    const context = await browser.newContext({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 2, hasTouch: true, isMobile: true });
    const page = await context.newPage();
    watch(page, name);
    await page.goto(guestUrl);
    await page.waitForSelector('#join:not([hidden]) #name');
    if (name === 'Anna') await shot(page, 'phone-1-join');
    await page.fill('#name', name);
    await page.click('#go');
    await page.waitForSelector('#main:not([hidden])');
    return page;
  };
  const anna = await phone('Anna');
  const tom = await phone('Tom');
  await tv.waitForFunction(() => document.querySelectorAll('#room .pill').length === 2);
  await shot(tv, 'tv-2-joined');

  // ── The owner begins; Anna picks, rates, tags and names ──
  owner.say('begin');
  await tv.waitForSelector('#show:not([hidden]) #pic');
  await tv.waitForFunction(() => { const i = document.querySelector('#pic'); return i.complete && i.naturalWidth > 0; });
  await anna.waitForFunction(() => { const i = document.querySelector('#pic'); return i.complete && i.naturalWidth > 0; });
  await anna.click('#heart');
  await anna.click('#stars button:nth-child(4)');
    assert.strictEqual(await anna.locator('#chips .chip.has').textContent(), 'Music', 'the tag the photo has');
  await anna.fill('#tagin', "Grandpa's choir");
  await anna.press('#tagin', 'Enter');
  await anna.waitForSelector('#chips .chip.mine');
  await anna.waitForSelector('#heart.on');
  await anna.waitForSelector('#stars button.on:nth-child(4)');
  await shot(anna, 'phone-2-photo');
  await anna.click('#whobtn');
  await anna.waitForSelector('#faces .face');
  assert.strictEqual(await anna.locator('#faces .face').count(), 4);
  await shot(anna, 'phone-3-faces');
  await anna.locator('#faces .face').nth(1).click();
  await anna.waitForSelector('#sheet:not([hidden]) #who');
  await anna.fill('#who', 'Uncle Per');
  await shot(anna, 'phone-4-name');
  await anna.click('#whosave');
  await anna.waitForSelector('#faces .face:not(.q)');
  await shot(anna, 'phone-5-named');

  // The TV shows who picked it and the tag, while it happens. One of two has rated: no average.
  await tv.waitForFunction(() => /Anna/.test(document.querySelector('#picked').textContent));
  await tv.waitForFunction(() => /Grandpa's choir/.test(document.querySelector('#tags').textContent));
  await tv.waitForFunction(() => /Uncle Per/.test(document.querySelector('#names').textContent));
  assert.strictEqual(await tv.locator('#rated').textContent(), '1 of 2 have rated');
  assert.ok(await tv.locator('#avg').isHidden(), 'no average before everyone rated');
  await shot(tv, 'tv-3-photo');

  // Tom rates too, with a hostile tag that must stay text everywhere.
  await tom.click('#stars button:nth-child(5)');
  await tom.click('#heart');
  await tom.fill('#tagin', '<img src=x onerror=boom()>');
  await tom.click('#tagadd');
  await tv.waitForFunction(() => /4\.5/.test(document.querySelector('#avg').textContent));
  await tv.waitForFunction(() => /<img src=x onerror=boom\(\)>/.test(document.querySelector('#tags').textContent));
  assert.strictEqual(await tv.locator('#tags img').count(), 0, 'a tag is never markup on the TV');
  assert.strictEqual(await anna.locator('#chips img').count(), 0, 'nor on a phone');
  await shot(tv, 'tv-4-everyone-rated');

  // Tom swipes on; the owner moves the TV; Anna follows it.
  await tom.click('#next');
  await tom.waitForFunction(() => /2 of/.test(document.querySelector('#count').textContent));
  await tom.click('#heart');
  owner.say('next');
  await anna.waitForSelector('#totv:not([hidden])');
  await anna.click('#totv');
  await anna.waitForFunction(() => /2 of/.test(document.querySelector('#count').textContent));
  await shot(anna, 'phone-6-second');
  // A photo the owner rated shows nothing of that rating.
  owner.say('next');
  await tv.waitForFunction(() => /^Photo 3 of/.test(document.querySelector('#where').textContent));
  assert.strictEqual(await tv.locator('#rated').textContent(), 'Waiting for everyone to rate');
  assert.ok(await tv.locator('#avg').isHidden());

  // ── Results ──
  owner.say('results');
  await tv.waitForSelector('#res:not([hidden]) .card');
  await tv.waitForTimeout(600);
  await shot(tv, 'tv-5-results');
  await anna.waitForSelector('#reslist .res');
  await anna.waitForFunction(() => [...document.querySelectorAll('#reslist img')].every((i) => i.complete && i.naturalWidth > 0));
  await shot(anna, 'phone-7-results');
  assert.strictEqual(await tv.locator('#cards .card').count(), 2);
  assert.strictEqual(await tv.locator('#cards .card').first().locator('.info .dot').count(), 2, 'the photo both picked is first');
  assert.match(await anna.locator('#reslist .res').first().textContent(), /2 picks.*4\.5/);
  owner.say('next');
  await tv.waitForSelector('#show:not([hidden]) #pic');
  await tv.waitForFunction(() => /^Place 1 of 2/.test(document.querySelector('#where').textContent));
  await shot(tv, 'tv-6-first-place');

  // ── A reload keeps a guest in; the owner removes Tom; the end ──
  await anna.reload();
  await anna.waitForSelector('#reslist .res');
  owner.say('remove 2');
  assert.match(await owner.line(), /^REMOVED Ok/);
  await tom.waitForSelector('#over:not([hidden])');
  assert.match(await tom.locator('#over').textContent(), /removed/i);
  await shot(tom, 'phone-8-removed');
  owner.say('end');
  assert.strictEqual(await owner.line(), 'ENDED');
  await anna.waitForSelector('#over:not([hidden])');
  await tv.waitForSelector('#over:not([hidden])');
  await shot(anna, 'phone-9-ended');
  await shot(tv, 'tv-7-ended');
  // After the end the address answers nothing at all.
  const gone = await tvContext.request.get(guestUrl).then(() => 'answered', () => 'refused');
  assert.strictEqual(gone, 'refused');
  // What is offered to the owner: Anna's entries; Tom's went with him.
  owner.say('offer');
  const offer = await owner.line();
  assert.ok(/Grandpa's choir/.test(offer) && /Uncle Per/.test(offer) && !/onerror/.test(offer), offer);

  await browser.close();
  owner.say('quit');
  owner.stop();
  assert.deepStrictEqual(problems, [], 'no page error, and nothing asked of another host');
  console.log('END TO END ok');
}

main().catch((e) => { console.error(e); process.exit(1); });
