'use strict';
/* Rescuing photos from a memory card, end to end, on a disk image of one
   (`--card FILE`): I opens the picker, ↵ reads the card; every photo on it
   is found (the noise between them is not a photo); keep some, Review
   copies them into a folder (↵) byte for byte, or into Photos (⇧↵); I goes
   back to the library. The card image never changes. */

const test = require('node:test');
const assert = require('node:assert');
const crypto = require('crypto');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { chromium } = require('playwright');
const { makeLibrary, startServer, openStart, keyed } = require('./helpers');
const { renderScenes, writeCard } = require('../fixture');

// 2023-08-12T07:00:00Z, shot at UTC+2 (09:00 on the camera's clock)
const T = Date.UTC(2023, 7, 12, 7, 0, 0);

let browser;
let srv;
let base;
let lib;
let cardFile;
let onCard;
const sha = (f) => crypto.createHash('sha256').update(fs.readFileSync(f)).digest('hex');

test.before(async () => {
  browser = await chromium.launch();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'uncapture-card-'));
  lib = path.join(tmp, 'library');
  await makeLibrary(browser, lib, [2, 1], { scenes: 2 });
  const art = await renderScenes(browser, 4, [[2400, 1600]]);
  cardFile = path.join(tmp, 'EOS_DIGITAL.img');
  // three clusters on the card: 3 photos 2 s apart, 1 alone, 2 photos 3 s apart
  const at = (k) => T + k;
  onCard = writeCard(cardFile, [
    { t: at(0), tz: 120, image: art[0][0] },
    { t: at(2000), tz: 120, image: art[1][0] },
    { t: at(4000), tz: 120, image: art[2][0] },
    { t: at(3600_000), tz: 120, image: art[3][0] },
    { t: at(7200_000), tz: 120, image: art[0][0] },
    { t: at(7203_000), tz: 120, image: art[1][0], at: 12 << 20 },
  ]);
  srv = startServer(lib, { args: ['--card', cardFile] });
  base = await srv.base;
});

test.after(async () => {
  if (browser) await browser.close();
  if (srv) srv.proc.kill();
});

const settle = (page, ms = 80) => page.waitForTimeout(ms);

test('read a card, keep some, rescue them into a folder and into Photos, back to the library', async () => {
  const before = sha(cardFile);
  const { page, errors } = await openStart(browser, base);
  assert.equal(await page.$eval('#card-row', (e) => e.hidden), true, 'the library has no card row');

  // I: the cards there are (here, the image given with --card)
  await page.keyboard.press('i');
  await page.waitForSelector('#cards:not([hidden]) .card-item');
  assert.match(await page.$eval('#cards-list', (e) => e.textContent), /EOS_DIGITAL\.img.*disk image · 17 MB/);
  // ↵ reads it: the page comes back as the card's
  await Promise.all([page.waitForEvent('load'), page.keyboard.press('Enter')]);
  await page.waitForSelector('body.on-card #start:not([hidden])');
  assert.equal(await page.$eval('#card-mark', (e) => e.textContent), 'EOS_DIGITAL.img');
  await page.waitForFunction(() => /Read in full/.test(document.querySelector('#card-text').textContent), null, { timeout: 15000 });
  assert.match(await page.$eval('#card-text', (e) => e.textContent), /6 photos found/);
  await page.waitForFunction(() => /^3 clusters · 6 photos$/.test(document.querySelector('#big-n').textContent));
  // the card's own row; none of the library's
  for (const sel of ['#opt-daily', '#opt-videos', '#opt-shots', '#start-card']) assert.equal(await page.$eval(sel, (e) => getComputedStyle(e.closest('label, p, span') || e).display), 'none', sel);
  assert.ok((await page.$eval('#card-bar .card-found', (p) => p.getAttribute('d').split('M').length - 1)) >= 2, 'ticks where photos were found');

  // the clusters: 1 keeps one to rescue; nothing is dimmed (nothing is deleted)
  await page.keyboard.press('Enter');
  await page.waitForSelector('#viewer:not([hidden]) .look');
  assert.equal(await page.$$eval('#stage .look', (l) => l.length), 3);
  assert.match(await page.$eval('#stage .caption', (c) => c.textContent), /12 Aug 2023\s+09:00:00/);
  await page.keyboard.press('2');
  await settle(page);
  assert.equal(await page.$$eval('#stage .look.keep', (l) => l.length), 1);
  assert.equal(await page.$$eval('#stage .look.del', (l) => l.length), 0);
  assert.match(await page.$eval('#c-del', (e) => e.textContent), /^1 to rescue so far/);
  // D takes a keep off, never marks for deletion; S and H are Photos'
  await page.keyboard.press('Tab');
  await page.keyboard.press('d');
  await settle(page);
  assert.equal(await page.$$eval('#stage .look.del', (l) => l.length), 0);
  await page.keyboard.press('s');
  await page.waitForFunction(() => /Hearts are for Photos/.test(document.querySelector('#toast').textContent));
  // the last cluster: keep both
  await page.keyboard.press('End');
  await settle(page);
  await page.keyboard.press('a');
  await settle(page);
  assert.match(await page.$eval('#c-del', (e) => e.textContent), /^3 to rescue so far/);

  // Review: what's kept; X leaves one on the card; ↵ copies the rest into a folder
  await page.keyboard.press('r');
  await page.waitForFunction(() => /^Rescue 3 photos · about \d+ (KB|MB)$/.test(document.querySelector('#review-title').textContent));
  assert.equal(await page.$eval('#delete-btn', (b) => b.textContent.trim()), 'Save to a folder ↵');
  await page.keyboard.press('End');
  await page.keyboard.press('x');
  await page.waitForFunction(() => /^Rescue 2 photos/.test(document.querySelector('#review-title').textContent));
  await page.keyboard.press('Enter');
  await page.waitForSelector('#cleared:not([hidden])');
  assert.match(await page.$eval('#cleared', (e) => e.textContent), /rescued.*Copied 2 photos off the card into ~\/Pictures\/Rescued\/EOS_DIGITAL\.img \d{4}-\d\d-\d\d/);
  const dirs = fs.readdirSync(path.join(srv.home, 'Pictures', 'Rescued'));
  assert.equal(dirs.length, 1);
  const folder = path.join(srv.home, 'Pictures', 'Rescued', dirs[0]);
  // named by when they were taken (the camera's clock), byte for byte the card's
  assert.deepEqual(fs.readdirSync(folder).sort(), ['2023-08-12 09.00.02.JPG', '2023-08-12 11.00.00.JPG']);
  assert.ok(fs.readFileSync(path.join(folder, '2023-08-12 09.00.02.JPG')).equals(onCard[1].bytes));
  assert.ok(fs.readFileSync(path.join(folder, '2023-08-12 11.00.00.JPG')).equals(onCard[4].bytes));
  // rescued: marked so, and the keeps are off
  await page.waitForSelector('#review', { state: 'hidden' });
  assert.match(await page.$eval('#c-del', (e) => e.textContent), /^0 to rescue so far/);
  assert.match(await page.$eval('#stage', (e) => e.textContent), /✓ rescued/);

  // the last one into Photos (here the fake library: a file in its folder)
  await page.keyboard.press('2');
  await settle(page, 400);
  await page.keyboard.press('r');
  await page.waitForFunction(() => /^Rescue 1 photo /.test(document.querySelector('#review-title').textContent));
  await page.keyboard.press('Shift+Enter');
  await page.waitForFunction(() => /Added 1 photo to Photos/.test(document.querySelector('#cleared').textContent));
  assert.ok(fs.readFileSync(path.join(lib, '2023-08-12 11.00.03.JPG')).equals(onCard[5].bytes));

  // nothing on the card changed
  assert.equal(sha(cardFile), before);

  // I: back to the library, which now has the photo added to it
  await Promise.all([page.waitForEvent('load'), page.keyboard.press('i')]);
  await page.waitForSelector('body:not(.on-card) #start:not([hidden])');
  await page.waitForFunction(() => S.server.source === 'fake' && S.assets.length === 4, null, { timeout: 10000 });
  assert.deepEqual(errors, []);
  await page.close();
});

test('the card API: only the cards there are, and nothing deleted from one', async () => {
  const get = (u) => fetch(base + u, { headers: keyed(base) }).then((r) => r.json());
  const post = (u, body) => fetch(base + u, { method: 'POST', headers: keyed(base, { 'X-Uncapture': '1', 'Content-Type': 'application/json' }), body: JSON.stringify(body) }).then(async (r) => ({ status: r.status, data: await r.json() }));
  const list = await get('/api/card/list');
  assert.deepEqual(list.cards.map((c) => c.id), ['image-0']);
  assert.equal(list.cards[0].path, undefined, 'no paths for the page');
  assert.equal((await post('/api/card/open', { id: '/etc/passwd' })).status, 404);
  assert.equal((await post('/api/card/open', { id: 'image-0' })).status, 200);
  // opened again: what was read is remembered, not read again
  const st = await get('/api/card/status');
  assert.equal(st.card.done, true);
  assert.equal(st.card.found, 6);
  // the card's API: no delete, no hearts, no hiding
  const assets = (await get('/api/assets')).assets;
  for (const u of ['/api/delete', '/api/favorite', '/api/hide']) assert.equal((await post(u, { ids: [assets[0][0]] })).status, 400, u);
  // a rescue of what isn't kept copies nothing
  assert.equal((await post('/api/rescue', { ids: [assets[0][0]], to: 'folder' })).data.rescued, 0);
  // without the key, nothing
  assert.equal((await fetch(base + '/api/card/list')).status, 401);
  await post('/api/card/close', {});
  assert.equal((await get('/api/state')).source, 'fake');
});
