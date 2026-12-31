'use strict';
// The page in a real browser, served by the real program:
//   KURWA=<kurwa binary> PLAYWRIGHT=<playwright-core dir> [CHROME=<binary>] [SHOTS=<dir>] node ui/test/page.browser.js
const assert = require('node:assert/strict');
const { mkdtempSync, mkdirSync, readFileSync, writeFileSync, rmSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { spawn } = require('node:child_process');
const { createInterface } = require('node:readline');
const { chromium } = require(process.env.PLAYWRIGHT || 'playwright-core');

/** The program on a directory of its own, with what the test asks of it: the page's API (the person) and MCP (an AI). */
async function start(dir) {
  const run = spawn(process.env.KURWA || 'kurwa', ['ui', '--no-open', '--port', '0', '--dir', dir, '--model', join(dir, 'no-model')], { stdio: ['ignore', 'pipe', 'inherit'] });
  const port = await new Promise((done, fail) => {
    run.on('error', fail); run.on('exit', (c) => fail(new Error(`kurwa ui ended with ${c}`)));
    createInterface({ input: run.stdout }).on('line', (l) => { const m = /127\.0\.0\.1:(\d+)\/$/.exec(l); if (m) done(Number(m[1])); });
  });
  const ask = async (path, body) => {
    const r = await fetch(`http://127.0.0.1:${port}${path}`, body === undefined ? {} : { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });
    const v = await r.json();
    assert.ok(r.ok, `${path}: ${v.error}`);
    return v;
  };
  const topics = async () => Promise.all((await ask('/api/knowledge')).nodes.map((n) => ask(`/api/topic?key=${encodeURIComponent(n.key)}`)));
  return {
    port, ask, stop: () => new Promise((done) => { run.removeAllListeners('exit'); run.on('exit', done); run.kill('SIGTERM'); }),
    facts: async () => (await topics()).flatMap((t) => t.facts), docs: async () => (await topics()).flatMap((t) => t.docs),
    ai: async (name, args) => { const { result } = await ask('/mcp', { jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name, arguments: args } }); assert.ok(!result.isError, result.content[0].text); return Number((/F(\d+)/.exec(result.content[0].text) || [])[1]); },
  };
}

(async () => {
  const d = mkdtempSync(join(tmpdir(), 'kpage-'));
  mkdirSync(join(d, 'notes', 'Рецепты'), { recursive: true });
  writeFileSync(join(d, 'notes', 'vpn.md'), '# Office VPN\n\nUse the <b>tunnel</b> from home.\n\n## Keys\n\nAsk the desk.');
  writeFileSync(join(d, 'notes', 'Рецепты', 'soup.md'), '# Борщ\n\nСвёкла запекается целиком.');
  const mem = await start(join(d, 'store'));
  const { port } = mem;
  const b = await chromium.launch({ executablePath: process.env.CHROME || undefined });
  const errors = [], others = [];
  let page;
  try {
    const ctx = await b.newContext({ viewport: { width: 1360, height: 860 } });
    const p = page = await ctx.newPage();
    p.setDefaultTimeout(6000);
    p.on('pageerror', (e) => errors.push(e.message));
    p.on('console', (m) => { if (m.type() === 'error') errors.push(m.text()); });
    const shot = (n) => (process.env.SHOTS ? p.screenshot({ path: join(process.env.SHOTS, `${n}.png`) }) : null);
    await p.goto(`http://127.0.0.1:${port}/`);
    await p.waitForSelector('[data-ktree] [data-node="root:memory"]');

    // a topic, and a fact on it from the drawer
    await p.click('[data-new-topic]');
    await p.fill('dialog input[type=text]', 'Работа');
    await p.click('dialog button[type=submit]');
    await p.waitForSelector('[data-knode="topic:работа"]');
    await p.click('[data-knode-add]');
    await p.fill('[data-fact-text]', 'Релизы идут по вторникам');
    await p.press('[data-fact-text]', 'Enter');
    await p.waitForSelector('.kt-pane .fact.confirmed');
    assert.equal((await mem.facts()).find((x) => x.status === 'confirmed').topic, 'работа');

    // a folder
    await p.click('[data-knowledge-tab=folders]');
    await p.fill('[data-folder]', join(d, 'notes'));
    await p.click('text=Connect folder');
    await p.waitForSelector('[data-folder-row]');
    await shot('folders');

    // what an AI does shows by itself; the person decides
    const f = (await mem.facts()).find((x) => x.status === 'confirmed');
    await mem.ai('update_fact', { id: `F${f.id}`, text: 'Релизы идут по четвергам' });
    await mem.ai('remember', { text: 'The office is closed on Friday', topic: 'работа' });
    await p.waitForFunction(() => document.querySelector('[data-review-n]')?.textContent === '2');
    await p.click('[data-knowledge-tab=review]');
    await p.waitForSelector('.fact del');
    // a close fact is shown beside a proposal, for the person to judge
    const near = await mem.ai('remember', { text: 'The office is closed on Monday', topic: 'работа' });
    await p.waitForSelector(`[data-fact="${near}"] [data-close]`);
    assert.match(await p.textContent(`[data-fact="${near}"] [data-close]`), /The office is closed on Friday/);
    await shot('review');
    await mem.ask(`/api/facts/${near}/reject`, {});
    await p.waitForFunction(() => document.querySelectorAll('.fact').length === 2);
    await p.locator('.fact', { hasText: 'четвергам' }).getByText('Confirm', { exact: true }).click();
    await p.waitForFunction(() => document.querySelectorAll('.fact').length === 1);
    await p.getByText('Reject', { exact: true }).click();
    await p.waitForSelector('.zero');
    assert.equal((await mem.facts()).find((x) => x.id === f.id).status, 'retired');

    // the search: another form of the word; a note's HTML stays text
    await p.fill('[data-search]', 'релиза');
    await p.press('[data-search]', 'Enter');
    await p.waitForSelector('[data-hit=fact] mark');
    await p.fill('[data-search]', 'tunnel');
    await p.press('[data-search]', 'Enter');
    await p.waitForSelector('[data-hit=part]');
    assert.equal(await p.locator('[data-hit=part] b').count(), 0);
    await shot('search');
    await p.click('[data-hit=part] a');
    await p.waitForSelector('.part');

    // without the model: the page says so, and offers it
    await p.click('[data-knowledge-tab=folders]');
    await p.waitForSelector('[data-model=off] button');
    await shot('model');

    // a fact made from a sentence of a note; the note changes, the fact is in doubt, the person decides
    await p.goto(`http://127.0.0.1:${port}/#knowledge/doc/${(await mem.docs()).find((x) => x.path === 'vpn.md').id}`);
    await p.waitForSelector('[data-make-fact]');
    await p.locator('.part', { hasText: 'Ask the desk' }).click({ clickCount: 3 });
    await p.click('[data-make-fact]');
    await p.fill('[data-made]', 'Keys are given out by the desk');
    await p.fill('dialog [data-said]', 'Анна');
    await p.fill('dialog [data-from]', '2026-02-01');
    await shot('make');
    await p.click('dialog button[type=submit]');
    await p.waitForFunction(() => !document.querySelector('dialog'));
    const made = (await mem.facts()).find((x) => x.said === 'Анна');
    assert.equal(made.basis[0].ok, true);
    assert.equal(made.from, '2026-02-01');
    writeFileSync(join(d, 'notes', 'vpn.md'), '# Office VPN\n\nUse the tunnel from home.');
    await mem.ask('/api/folders/sync', {});
    await p.click('[data-knowledge-tab=review]');
    await p.waitForSelector(`[data-fact="${made.id}"] [data-doubt]`);
    await shot('doubt');
    await p.click('text=No longer true');
    await p.fill('[data-until]', '2026-11-01');
    await p.click('dialog button[type=submit]');
    await p.waitForSelector('.zero');
    assert.equal((await mem.facts()).find((x) => x.id === made.id).to, '2026-11-01');
    await p.fill('[data-search]', 'desk');
    await p.press('[data-search]', 'Enter');
    await p.waitForFunction(() => /Results for "desk"/.test(document.body.textContent));
    assert.equal(await p.locator('[data-hit=fact]').count(), 0);
    await p.fill('[data-at]', '2026-05-01');
    await p.waitForSelector('[data-hit=fact]');
    await shot('asof');

    // a topic is published: what would leave is shown first, a fact is left out, the signed file is saved
    const topic = (await mem.ask('/api/topics', { parent: '', title: 'Клиенты' })).key;
    for (const [text, said] of [['Write first to customers who missed a visit', 'Анна'], ['Two sentences are enough for a message', 'you'], ['Olga earns a lot', 'you']]) await mem.ask('/api/facts', { topic, text, said });
    await p.goto(`http://127.0.0.1:${port}/#knowledge/node/topic/${encodeURIComponent(topic)}`);
    await p.click('[data-publish]');
    await p.click('[data-look]');
    await p.waitForSelector('[data-problems]');
    assert.equal(await p.locator('[data-sign]').isDisabled(), true);
    await p.fill('[name=solves]', 'Customers do not return');
    await p.fill('[name=not_for]', 'Online shops');
    await p.fill('[name=publisher]', 'anna');
    await p.fill('[name=name]', 'returning');
    await p.click('[data-look]');
    await p.waitForSelector('[data-goes]');
    assert.match(await p.textContent('[data-names]'), /Анна/);
    await p.locator('[data-goes]', { hasText: 'Olga' }).locator('input').click();
    await p.waitForSelector('[data-left]');
    assert.equal(await p.locator('[data-goes]').count(), 2);
    await shot('publish');
    const [saved] = await Promise.all([p.waitForEvent('download'), p.click('[data-sign]')]);
    assert.equal(saved.suggestedFilename(), 'returning-1.kurwa.json');
    const file = readFileSync(await saved.path(), 'utf8');
    assert.ok(file.includes('missed a visit') && !file.includes('Olga'));
    await p.waitForSelector('[data-published="anna/returning"]');

    // the same file at another person's: looked at, connected, found beside their own, made theirs, removed
    const two = await start(join(d, 'other'));
    others.push(two);
    await two.ask('/api/facts', { topic: '', text: 'Customers who missed a visit get a call' });
    await p.goto(`http://127.0.0.1:${two.port}/#knowledge/connectors`);
    const choose = (name, text) => p.setInputFiles('[data-connector-file]', { name, mimeType: 'application/json', buffer: Buffer.from(text) });
    await choose('bad.json', file.replace('missed a visit', 'came last week'));
    await p.waitForSelector('[data-refused]');
    assert.match(await p.textContent('[data-refused]'), /changed after it was signed/);
    await p.click('dialog button[type=submit]');
    await p.waitForFunction(() => !document.querySelector('dialog'));
    await choose('returning-1.kurwa.json', file);
    await p.waitForSelector('dialog >> text=Not for');
    await shot('connector-look');
    await p.click('dialog button[type=submit]');
    await p.waitForSelector('[data-connector="anna/returning"]');
    await shot('connectors');
    await p.fill('[data-search]', 'customers missed visit');
    await p.press('[data-search]', 'Enter');
    await p.waitForSelector('[data-lent] [data-borrowed]');
    assert.equal(await p.locator('[data-hit=fact]').count(), 1);
    await shot('lent');
    await p.locator('[data-lent] [data-mine]').first().click();
    await p.click('dialog button[type=submit]');
    await p.waitForFunction(() => !document.querySelector('dialog'));
    const taken = (await two.facts()).find((x) => x.basis);
    assert.equal(taken.basis[0].ok, true);
    await p.click('[data-knowledge-tab=connectors]');
    await p.click('[data-connector] a');
    await p.waitForSelector('[data-borrowed] .pill.ok');
    await shot('connector');
    await p.click('[data-pause]');
    await p.waitForSelector('main > .kill');
    await p.click('[data-disconnect]');
    await p.click('dialog button[type=submit]');
    await p.waitForSelector('[data-connector-file]');
    assert.equal(await p.locator('[data-connector]').count(), 0);
    assert.equal((await two.facts()).length, 2);
    await p.goto(`http://127.0.0.1:${two.port}/#knowledge/node/root/memory`);
    await p.waitForSelector('.fact >> text=not connected');

    // it changed on a day: the old text stays as the past
    await p.goto(`http://127.0.0.1:${port}/#knowledge/node/topic/${encodeURIComponent('работа')}`);
    await p.locator('.fact.confirmed', { hasText: 'четвергам' }).getByText('Edit', { exact: true }).click();
    await p.click('dialog button[type=submit]');
    await p.waitForFunction(() => !document.querySelector('dialog'));
    assert.equal((await mem.facts()).find((x) => /четвергам/.test(x.text)).said, undefined, 'saving does not change who said it');
    await p.locator('.fact.confirmed', { hasText: 'четвергам' }).getByText('Edit', { exact: true }).click();
    await p.fill('dialog textarea', 'Релизы идут по пятницам');
    await p.fill('[data-since]', '2026-12-01');
    await shot('edit');
    await p.click('dialog button[type=submit]');
    await p.waitForSelector('.fact.confirmed >> text=пятницам');
    assert.equal((await mem.facts()).find((x) => /четвергам/.test(x.text)).to, '2026-12-01');

    // the tree and the map
    await p.click('[data-knowledge-tab=tree]');
    await p.click('[data-node="topic:работа"]');
    await p.waitForSelector('.kt-pane.open .fact');
    await shot('tree');
    await p.click('[data-tree-as=map]');
    await p.waitForSelector('[data-map-node="topic:рецепты"]');
    await shot('map');
    // closing the drawer gives the map its width back: the tree is fitted to it, unless it was moved by hand
    const at = () => p.locator('[data-ktree-map] svg > g').getAttribute('transform');
    const closed = async () => { await p.click('[data-tree-drawer-close]'); await p.waitForSelector('.kt-pane.open', { state: 'hidden' }); await p.waitForTimeout(400); };
    await closed();
    const after = await at();
    await p.click('[data-map-fit]');
    assert.equal(after, await at(), 'the map is fitted again when the drawer closes');
    await p.click('[data-map-node="topic:работа"]');
    await p.waitForSelector('.kt-pane.open .fact');
    await p.waitForTimeout(400);
    await p.click('[data-map-zoom=in]');
    const mine = await at();
    await closed();
    assert.equal(await at(), mine, 'a map zoomed by hand stays as it is');
    await p.click('[data-tree-as=tree]');
    // a view that is slow to come does not land on top of the one opened after it
    await p.click('[data-knowledge-tab=review]');
    await p.waitForSelector('.zero');
    await p.route('**/api/knowledge', async (r) => { await new Promise((n) => setTimeout(n, 700)); await r.continue(); });
    await p.click('[data-knowledge-tab=tree]');
    await p.click('[data-knowledge-tab=connect]');
    await p.waitForSelector('text=claude mcp add');
    await p.waitForTimeout(1200);
    assert.equal(await p.locator('text=claude mcp add').count(), 1);
    await p.unroute('**/api/knowledge');
    await shot('connect');

    // a phone, dark
    await p.emulateMedia({ colorScheme: 'dark' });
    await p.setViewportSize({ width: 390, height: 800 });
    await p.goto(`http://127.0.0.1:${port}/#knowledge/tree/${encodeURIComponent('topic:работа')}`);
    await p.reload();
    await p.waitForSelector('.kt-pane.open .fact');
    await shot('phone');
    assert.ok(await p.evaluate(() => document.documentElement.scrollWidth <= innerWidth), 'no sideways scroll on a phone');
    assert.deepEqual(errors, []);
    console.log('page ok');
  } catch (e) {
    console.error('page errors:', errors);
    if (page && process.env.SHOTS) await page.screenshot({ path: join(process.env.SHOTS, 'failed.png') });
    throw e;
  } finally { await b.close(); for (const x of [mem, ...others]) await x.stop(); rmSync(d, { recursive: true, force: true }); }
})().catch((e) => { console.error(e); process.exitCode = 1; });
