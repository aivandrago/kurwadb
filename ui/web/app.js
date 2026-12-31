'use strict';
// The page of `kurwa ui`. The tree is dop's own knowledge-tree.js, unchanged but for a few words; it calls the helpers
// of the page around it (h, ico, api, shell, route, nav, knowledgeTabs, factForm, knodeBody, …), which are here.
// Data only ever goes in as text, never as HTML.
const $app = document.getElementById('app');
const dark = matchMedia('(prefers-color-scheme: dark)');
const paint = () => { document.documentElement.dataset.theme = dark.matches ? 'dark' : 'haze'; };
paint(); dark.addEventListener('change', paint);

function h(tag, attrs, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (k === 'class') e.className = v;
    else e.setAttribute(k, v === true ? '' : String(v));
  }
  for (const c of kids.flat(Infinity)) if (c !== undefined && c !== null && c !== false) e.append(c instanceof Node ? c : document.createTextNode(String(c)));
  return e;
}
function ico(d, size) {
  const NS = 'http://www.w3.org/2000/svg';
  const s = document.createElementNS(NS, 'svg');
  for (const [k, v] of Object.entries({ width: size || 15, height: size || 15, viewBox: '0 0 16 16', fill: 'none', stroke: 'currentColor', 'stroke-width': 1.6, 'stroke-linecap': 'round', 'stroke-linejoin': 'round', 'aria-hidden': 'true' })) s.setAttribute(k, v);
  const p = document.createElementNS(NS, 'path');
  p.setAttribute('d', d);
  s.append(p);
  return s;
}
const cap = (s) => s.charAt(0).toUpperCase() + s.slice(1);
const many = (n, one, more) => `${n === 0 ? 'no' : n} ${n === 1 ? one : more || `${one}s`}`;
const enc = encodeURIComponent;
async function api(method, url, body) {
  let r;
  try { r = await fetch(url, { method, ...(method === 'POST' ? { headers: { 'content-type': 'application/json' }, body: JSON.stringify(body || {}) } : {}) }); } catch { throw new Error('kurwa ui is not running: start it again in the terminal'); }
  const v = await r.json();
  if (!r.ok) throw new Error(v.error || `error ${r.status}`);
  return v;
}
let toastT = 0;
function toast(text) { const t = document.getElementById('toast'); t.textContent = text; clearTimeout(toastT); toastT = setTimeout(() => { t.textContent = ''; }, 5000); }
/** An action of a button: one at a time, its error said, the page drawn again. */
async function act(btn, fn, said) {
  btn.disabled = true;
  try { const v = await fn(); if (said) toast(typeof said === 'function' ? said(v) : said); await draw(); return v; } catch (e) { toast(e.message); return undefined; } finally { btn.disabled = false; }
}
const when = (at) => new Date(at).toLocaleDateString(undefined, { day: 'numeric', month: 'short', year: 'numeric' });

// ---------------------------------------------------------------- what the tree asks of the page around it
let live = false; // drawn again because something changed, not because the person did something
const nav = { drawn() {}, restoring: () => false };
function route() {
  const raw = location.hash.replace(/^#\/?/, '');
  const i = raw.indexOf('?');
  const [view, ...rest] = (i < 0 ? raw : raw.slice(0, i)).split('/');
  const de = (x) => { try { return decodeURIComponent(x); } catch { return x; } };
  return { view: view || 'knowledge', arg: rest.length ? rest.map(de).join('/') : undefined, q: i < 0 ? '' : raw.slice(i) };
}
const KIND_LABEL = { root: 'everything', topic: 'topic' };
const ROOT_ICON = 'M2.5 3.5c1.8-.7 3.8-.5 5.5.7 1.7-1.2 3.7-1.4 5.5-.7v9c-1.8-.7-3.8-.5-5.5.7-1.7-1.2-3.7-1.4-5.5-.7zM8 4.2v9';
const TOPIC_ICON = 'M2 4.5h4.3l1.4 1.5H14v6.5H2z';
window.KTREE_HOST = {
  icons: { root: ROOT_ICON, topic: TOPIC_ICON }, colours: { root: 'var(--ink)', topic: 'var(--blk-teal)' },
  intro: 'What you and your AI know, by topic. A fact you add counts at once; what an AI writes waits under To review.',
  heading: (v) => `Topics (${v.nodes.length - 1})`,
};
const keyOf = (id) => (id.startsWith('topic:') ? id.slice(6) : '');
const idOf = (key) => (key ? `topic:${key}` : 'root:memory');
const knodeHref = (n) => `#knowledge/node/${n.kind}/${enc(n.name)}`;
const treeHref = (key) => `#knowledge/tree/${enc(idOf(key))}`;
const factNodes = (nodes) => nodes.map((n) => ({ id: n.id, label: n.key ? n.key.split('/').map((_, i, a) => (nodes.find((x) => x.key === a.slice(0, i + 1).join('/')) || {}).title).join(' › ') : n.title })).sort((a, b) => (a.id === 'root:memory' ? -1 : b.id === 'root:memory' ? 1 : a.label.localeCompare(b.label)));
const topicSelect = (nodes, value, label) => { const s = h('select', { 'aria-label': label }, nodes.map((n) => h('option', { value: n.id }, n.label))); s.value = value; return s; };
let review = 0;
async function loadKnowledgeCount() { const r = await api('GET', '/api/rev'); review = r.review; seen = r.rev; return review; }
const quickHint = () => h('p', { class: 'muted small' }, 'Never put a password or key here.');
const knodeSync = () => {};

const today = () => { const d = new Date(); return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`; };
const dayText = (s) => when(`${s}T12:00:00`);
const field = (label, input) => h('label', {}, h('span', { class: 'lbl', style: 'display:block' }, label), input);
/** The three answers of a claim as inputs. `value()` gives what the API takes; the grounds are only sent when changed. */
function claimFields(f = {}) {
  const said = h('input', { type: 'text', 'aria-label': 'Who said it', value: f.said ?? '', maxlength: 120, 'data-said': '' });
  const from = h('input', { type: 'date', 'aria-label': 'True from', value: f.from || '', 'data-from': '' });
  const to = h('input', { type: 'date', 'aria-label': 'No longer true from', value: f.to || '', 'data-to': '' });
  const link = h('input', { type: 'url', 'aria-label': 'A link it rests on', placeholder: 'https://…', 'data-link': '' });
  let basis = (f.basis || []).slice(), changed = false;
  const list = h('ul', { class: 'docs' });
  const draw = () => list.replaceChildren(...basis.map((g) => h('li', {}, ground(g), ' ', h('button', { type: 'button', class: 'linkish', onclick: () => { basis = basis.filter((x) => x !== g); changed = true; draw(); } }, 'Take off'))));
  draw();
  return { el: [field('Who said it (you, or a name)', said), h('div', { class: 'row' }, field('True from', from), field('No longer true from', to)), basis.length ? h('div', {}, h('span', { class: 'lbl' }, 'It rests on'), list) : null, field('Add a link it rests on', link), h('p', { class: 'muted small', style: 'margin:0' }, 'To rest it on a note, open the note, select the sentence and choose "Make a fact from the selection".')],
    value: () => ({ said: said.value, from: from.value, to: to.value, ...(changed || link.value.trim() ? { basis: [...basis, ...(link.value.trim() ? [{ link: link.value.trim() }] : [])] } : {}) }) };
}
/** One ground, as it is shown. */
const ground = (g) => (g.link ? h('a', { href: g.link, rel: 'noreferrer noopener', target: '_blank' }, g.link)
  : g.note ? h('span', {}, h('a', { href: `#knowledge/doc/${g.note}` }, g.title), `: “${g.quote}”`) : g.borrowed ? h('span', {}, h('span', { class: 'key' }, g.borrowed.split('#')[0]), g.title ? `: ${g.title}` : '') : h('span', { class: 'key' }, `F${g.fact}`));

function factForm(nodes, preset, o = {}) {
  const text = h('input', { type: 'text', placeholder: 'One plain statement, e.g. "Backups run every night at 02:00"', 'aria-label': 'Add a fact', 'data-fact-text': '' });
  const sel = topicSelect(nodes, preset, 'Topic');
  const always = h('input', { type: 'checkbox' });
  const more = claimFields({ said: 'you' });
  const add = h('button', { type: 'submit', class: 'btn pri', 'data-fact-add': '' }, 'Add fact');
  if (o.focus) requestAnimationFrame(() => text.focus());
  return h('form', { class: 'kquick', onsubmit: (e) => {
    e.preventDefault();
    if (!text.value.trim()) return text.focus();
    return act(add, async () => { const f = await api('POST', '/api/facts', { topic: keyOf(sel.value), text: text.value, always: always.checked, ...more.value() }); text.value = ''; return f; }, (f) => (f.duplicate ? `Known already: ${f.text}` : f.close ? `Fact added. Close to it: F${f.close[0].id}, ${f.close[0].text}` : 'Fact added'));
  } }, text, sel, h('label', { title: 'Given to the AI with every search in this topic' }, always, 'Always give it'), add,
    h('details', { class: 'more', 'data-more': '' }, h('summary', {}, 'Who said it, since when, what it rests on'), h('div', { class: 'form', style: 'margin-top:8px' }, more.el)));
}

const TABS = [['tree', 'Topics'], ['review', 'To review'], ['folders', 'Folders'], ['connectors', 'Connectors'], ['connect', 'Connect an AI']];
function knowledgeTabs(cur) {
  return [h('div', { class: 'phd' }, h('h1', {}, 'Memory'), h('button', { type: 'button', class: 'btn', 'data-new-topic': '', onclick: (e) => newTopic(e.currentTarget, keyOf((route().arg || '').replace(/^tree\//, ''))) }, 'New topic')),
    h('nav', { class: 'itabs', 'aria-label': 'Memory' }, TABS.map(([id, label]) => h('a', { href: `#knowledge/${id}`, class: cur === id ? 'on' : '', 'aria-current': cur === id ? 'page' : null, 'data-knowledge-tab': id }, label, id === 'review' ? h('span', { 'data-review-n': '' }, countPill()) : null)))];
}
const countPill = () => (review ? h('span', { class: 'pill you', style: 'margin-left:6px' }, String(review)) : null);
const paintCount = () => { for (const e of document.querySelectorAll('[data-review-n]')) e.replaceChildren(...[countPill()].filter(Boolean)); };

function shell(content) {
  const { arg, q } = route();
  const find = h('input', { type: 'search', placeholder: 'Search facts and notes', 'aria-label': 'Search facts and notes', 'data-search': '', value: (arg || '') === 'search' ? new URLSearchParams(q).get('q') || '' : '' });
  $app.replaceChildren(
    h('header', { class: 'top' }, h('a', { class: 'brand', href: '#knowledge/tree', style: 'color:inherit;text-decoration:none' }, 'KurwaDB'),
      h('form', { role: 'search', onsubmit: (e) => { e.preventDefault(); if (find.value.trim()) location.hash = `#knowledge/search?q=${enc(find.value.trim())}`; } }, find),
      h('span', { class: 'muted small' }, 'Only on this machine')),
    h('main', {}, content));
}

// ---------------------------------------------------------------- small dialogs
function ask(title, body, yes, run, tone) {
  const ok = h('button', { type: 'submit', class: `btn ${tone || 'pri'}` }, yes);
  const d = h('dialog', { 'aria-label': title, style: 'border:1px solid var(--line);border-radius:12px;background:var(--panel);color:var(--ink);padding:18px 20px;width:min(560px,92vw)' },
    h('form', { class: 'form', onsubmit: async (e) => { e.preventDefault(); const v = await act(ok, async () => (await run()) ?? {}); if (v !== undefined) d.close(); } },
      h('h2', { style: 'margin:0' }, title), body, h('div', { class: 'row' }, ok, h('button', { type: 'button', class: 'btn', onclick: () => d.close() }, 'Cancel'))));
  d.addEventListener('close', () => d.remove());
  document.body.append(d);
  d.showModal();
}
function newTopic(btn, parent) {
  const name = h('input', { type: 'text', 'aria-label': 'Name', placeholder: 'Name', required: '', maxlength: 120 });
  api('GET', '/api/knowledge').then((v) => {
    const nodes = factNodes(v.nodes);
    const sel = topicSelect(nodes, nodes.some((n) => n.id === idOf(parent)) ? idOf(parent) : 'root:memory', 'Under');
    ask('New topic', [name, h('label', {}, 'Under ', sel)], 'Create topic', async () => { const t = await api('POST', '/api/topics', { parent: keyOf(sel.value), title: name.value }); location.hash = treeHref(t.key); return t; });
  }).catch((e) => toast(e.message));
}
function editFact(f) {
  api('GET', '/api/knowledge').then((v) => {
    const text = h('textarea', { 'aria-label': 'Text' }, f.text);
    const sel = topicSelect(factNodes(v.nodes), idOf(f.topic), 'Topic');
    const always = h('input', { type: 'checkbox' }); always.checked = !!f.always;
    const more = claimFields(f);
    const since = h('input', { type: 'date', 'aria-label': 'It changed on', 'data-since': '' });
    ask(`Edit F${f.id}`, [text, h('label', {}, 'Topic ', sel), h('label', {}, always, 'Always give it to the AI in this topic'), more.el,
      f.status === 'confirmed' ? field('Not a correction: it changed on this day. The old text stays as the past', since) : null], 'Save', () => {
      const v = more.value();
      // a fact that takes over from a day says for itself who said it and what it rests on
      if (since.value) { delete v.from; if (!v.said) delete v.said; v.since = since.value; }
      return api('POST', `/api/facts/${f.id}`, { text: text.value, topic: keyOf(sel.value), always: always.checked, ...v });
    });
  }).catch((e) => toast(e.message));
}

function retireFact(f) {
  const until = h('input', { type: 'date', 'aria-label': 'No longer true from', value: today(), 'data-until': '' });
  const wrong = h('input', { type: 'checkbox', 'data-wrong': '' });
  wrong.addEventListener('change', () => { until.disabled = wrong.checked; });
  ask(`Retire F${f.id}`, [h('p', { style: 'margin:0' }, f.text), field('No longer true from', until), h('label', {}, wrong, 'It was never true')], 'Retire', async () => {
    const r = await api('POST', `/api/facts/${f.id}/retire`, wrong.checked ? { wrong: true } : { until: until.value });
    toast(`F${f.id} retired: you can restore it from its topic`); return r;
  });
}

// ---------------------------------------------------------------- facts
const who = (by) => (by.kind === 'person' ? 'you' : by.name);
function factCard(f, o = {}) {
  const b = (label, fn, cls) => h('button', { type: 'button', class: cls || 'linkish', onclick: (e) => fn(e.currentTarget) }, label);
  const post = (path, said) => (btn) => act(btn, () => api('POST', `/api/facts/${f.id}/${path}`), said);
  const deciding = f.status === 'proposed' || f.ask;
  const asking = !deciding && f.status === 'confirmed' && (f.doubt || f.stale);
  const span = [f.from ? `true from ${dayText(f.from)}` : '', f.wrong ? 'never true' : f.to ? `${f.from ? '' : 'true '}until ${dayText(f.to)}` : ''].filter(Boolean).join(' ');
  const why = f.ask ? `${f.ask.by.name} asks to retire this${f.ask.why ? `: ${f.ask.why}` : ''}` : f.old ? `${who(f.by)} proposes a new text` : f.status === 'proposed' ? `${who(f.by)} proposes` : '';
  return h('article', { class: `fact ${f.status}`, 'data-fact': f.id },
    f.old ? h('del', {}, f.old) : null, h('div', { class: 't' }, f.text),
    h('div', { class: 'm' }, h('span', { class: 'key' }, `F${f.id}`), o.topic ? h('a', { href: treeHref(f.topic) }, o.topic) : null,
      deciding ? h('span', { class: 'pill you' }, why) : f.status === 'retired' ? h('span', { class: 'pill' }, 'retired') : h('span', {}, f.said ? `${f.said === 'you' ? 'you' : f.said} said it` : f.by.kind === 'ai' ? 'an AI\'s own conclusion' : `by ${who(f.by)}`), span ? h('span', { 'data-span': '' }, span) : h('span', {}, when(f.updated)), f.always ? h('span', { class: 'pill ok' }, 'always given') : null,
      f.status !== 'retired' && !o.plain ? [b('Edit', () => editFact(f)), deciding || asking ? null : b('Retire', () => retireFact(f))] : null,
      f.status === 'retired' && !o.plain ? [b('Restore', post('restore', 'Restored')), b('Delete for good', () => ask(`Delete F${f.id} for good?`, h('p', { style: 'margin:0' }, 'Its text and earlier texts are removed from the memory. This cannot be undone.'), 'Delete', () => api('POST', `/api/facts/${f.id}/erase`), 'bad'))] : null),
    (f.basis || []).length ? h('ul', { class: 'grounds', 'data-grounds': '' }, f.basis.map((g) => h('li', {}, g.link ? null : g.borrowed && g.ok === undefined ? h('span', { class: 'pill' }, 'not connected') : h('span', { class: `pill ${g.ok ? 'ok' : 'you'}`, title: g.at ? `Looked at ${when(g.at)}` : null }, g.ok ? (g.note ? 'in the note' : g.borrowed ? 'still says it' : 'holds') : g.borrowed ? 'changed' : 'gone'), ground(g)))) : null,
    f.doubt && f.status !== 'retired' ? h('p', { class: 'kill', 'data-doubt': '', style: 'margin:8px 0 0' }, `In doubt: ${f.doubt.why}.`) : f.stale ? h('p', { class: 'muted', style: 'margin:8px 0 0' }, 'Nobody has confirmed this for a year. Is it still true?') : null,
    f.close && f.status === 'proposed' ? h('div', { class: 'small', 'data-close': '', style: 'margin:8px 0 0' }, h('span', { class: 'muted' }, 'Does one of these say it already?'),
      h('ul', { class: 'docs' }, f.close.map((x) => h('li', {}, h('a', { href: treeHref(x.topic), class: 'key' }, `F${x.id}`), ' ', x.text, x.status === 'proposed' ? h('span', { class: 'muted' }, ' · not confirmed yet') : null)))) : null,
    asking && !o.plain ? h('div', { class: 'row go' }, b('Still true', post('still', 'Kept, on your word'), 'btn pri'), b('No longer true', () => retireFact(f), 'btn')) : null,
    deciding && !o.plain ? h('div', { class: 'row go' }, b(f.ask ? 'Retire it' : 'Confirm', post('confirm', f.ask ? 'Retired' : 'Confirmed'), 'btn pri'), b(f.ask ? 'Keep it' : 'Reject', post('reject', f.ask ? 'Kept' : 'Rejected'), 'btn')) : null,
    (f.history || []).length && !o.plain ? h('details', { class: 'small' }, h('summary', {}, 'Earlier'), f.history.slice().reverse().map((x) => h('div', { class: 'muted' }, `${when(x.at)} · ${x.action} by ${x.by}: ${x.text}`))) : null);
}

/** A topic: beside the tree (o.pane) or on its own page. */
async function knodeBody(kind, name, o = {}) {
  const key = kind === 'root' ? '' : name;
  const d = await api('GET', `/api/topic?key=${enc(key)}`);
  const act1 = (label, fn) => h('button', { type: 'button', class: 'btn', onclick: (e) => fn(e.currentTarget) }, label);
  const facts = d.facts.filter((f) => f.status !== 'retired'), gone = d.facts.filter((f) => f.status === 'retired');
  const rename = () => { const t = h('input', { type: 'text', 'aria-label': 'Name', value: d.title, maxlength: 120 }); ask('Rename', t, 'Rename', () => api('POST', '/api/topics/rename', { key, title: t.value })); };
  const el = h('div', { class: 'knode', 'data-knode': d.id },
    key ? h('div', { class: 'kcrumb' }, h('a', { href: treeHref(key.split('/').slice(0, -1).join('/')) }, 'Up one topic')) : null,
    h('h1', {}, d.title),
    h('div', { class: 'row' }, o.pane ? h('button', { type: 'button', class: 'btn pri', 'data-knode-add': '', onclick: () => o.onAdd && o.onAdd() }, 'Add fact') : h('a', { class: 'btn pri', href: `${treeHref(key)}?add=1` }, 'Add fact'),
      act1('New topic here', (b) => newTopic(b, key)), act1('Rename', rename), act1('Share…', () => share(key, d.title)), h('a', { class: 'btn', href: `#knowledge/publish/${enc(key)}`, 'data-publish': '' }, 'Publish…'),
      key && !facts.length && !d.docs.length ? act1('Remove', (b) => act(b, async () => { await api('POST', '/api/topics/remove', { key }); location.hash = '#knowledge/tree'; }, 'Topic removed')) : null),
    facts.length ? facts.map((f) => factCard(f)) : d.docs.length ? null : h('p', { class: 'muted' }, 'Nothing here yet. Add a fact, or connect a folder of notes to this topic under Folders.'),
    d.docs.length ? [h('h3', {}, `Notes (${d.docs.length})`), h('ul', { class: 'docs' }, d.docs.map((x) => h('li', {}, h('a', { href: `#knowledge/doc/${x.id}` }, x.title), h('div', { class: 'muted small' }, x.path, x.masked ? ` · ${many(x.masked, 'secret-looking part')} masked` : ''))))] : null,
    gone.length ? h('details', {}, h('summary', {}, `Retired (${gone.length})`), h('div', { style: 'margin-top:8px' }, gone.map((f) => factCard(f)))) : null);
  return { d, el };
}
function share(key, title) {
  const file = h('input', { type: 'file', accept: '.json,application/json', 'aria-label': 'A file someone shared with you' });
  ask(`Share "${title}"`, [
    h('p', { style: 'margin:0' }, 'Saves the confirmed facts of this topic and the topics under it as one file. Read it before you send it: whoever has the file has the facts. Who said a fact and since when goes with it, also the names. Notes from folders, and what a fact rests on, are not in it.'),
    h('div', {}, h('button', { type: 'button', class: 'btn', onclick: (e) => act(e.currentTarget, async () => {
      const v = await api('GET', `/api/export?topic=${enc(key)}`);
      const a = h('a', { href: URL.createObjectURL(new Blob([JSON.stringify(v, null, 2)], { type: 'application/json' })), download: `${(key || 'memory').replace(/\//g, '-')}.memory.json` });
      a.click(); setTimeout(() => URL.revokeObjectURL(a.href), 5000);
      return v;
    }, (v) => `${many(v.facts.length, 'fact')} saved to a file`) }, 'Save the file')),
    h('label', {}, h('span', { class: 'lbl', style: 'display:block' }, 'Or bring in a file someone shared; its facts wait under To review'), file)], 'Import the file', async () => {
    if (!file.files[0]) throw new Error('Choose a file to import');
    let v; try { v = JSON.parse(await file.files[0].text()); } catch { throw new Error('That file is not one kurwa ui saved'); }
    const r = await api('POST', '/api/import', { topic: key, file: v });
    toast(`${many(r.added, 'fact')} to review${r.known ? `, ${r.known} known already` : ''}${r.refused ? `, ${r.refused} refused` : ''}`);
    return r;
  });
}

// ---------------------------------------------------------------- the other pages
async function reviewPage() {
  const [xs, v] = await Promise.all([api('GET', '/api/review'), api('GET', '/api/knowledge')]);
  const names = new Map(factNodes(v.nodes).map((n) => [keyOf(n.id), n.label]));
  shell([knowledgeTabs('review'), xs.length ? xs.map((f) => factCard(f, { topic: names.get(f.topic) })) : h('div', { class: 'zero' }, h('h3', {}, 'Nothing to review'), h('p', {}, 'When an AI proposes a fact, or you import a file someone shared, it waits here for you. So does a fact whose ground is gone, or that nobody confirmed for a year.'))]);
}
function marked(text, q) {
  // the words of the question as they stand, by their first letters: the search itself knows their other forms
  const ws = q.toLowerCase().split(/[^\p{L}\p{N}_]+/u).filter((w) => w.length > 2).map((w) => w.slice(0, Math.max(3, w.length - 2)));
  if (!ws.length) return text;
  return text.split(new RegExp(`((?<![\\p{L}\\p{N}_])(?:${ws.join('|')})[\\p{L}\\p{N}_]*)`, 'giu')).map((x, i) => (i % 2 ? h('mark', {}, x) : x));
}
/** What the search can do now, and the button that fetches the model. */
async function modelCard() {
  const el = h('div', { class: 'card', 'data-model': '', style: 'margin-top:14px' });
  const show = (m) => {
    el.dataset.model = m.state;
    const mb = (n) => `${Math.round(n / 1e6)} MB`;
    el.replaceChildren(h('b', {}, m.state === 'on' || m.state === 'reading' ? 'Searches by words and by meaning' : 'Searches by words only'),
      h('p', { class: 'muted small', style: 'margin:4px 0 0' }, m.state === 'getting' ? `Fetching the model: ${mb(m.got)} of ${mb(m.size)}` : m.state === 'reading' ? `Reading your memory with the model: ${m.left} left` : m.state === 'on' ? 'The multilingual model runs on this machine.' : `With the multilingual model it also finds by meaning, and an English note by a Russian question. ${mb(m.size)}, fetched once from huggingface.co; it runs on this machine and your notes stay here.`));
    if (m.error) el.append(h('p', { class: 'kill' }, m.error));
    if (m.state === 'off') el.append(h('button', { type: 'button', class: 'btn', style: 'margin-top:10px', onclick: async (e) => { e.currentTarget.disabled = true; try { show(await api('POST', '/api/model/get')); } catch (x) { toast(x.message); } } }, 'Fetch the model'));
    if (m.state === 'getting' || m.state === 'reading') setTimeout(async () => { if (el.isConnected) try { show(await api('GET', '/api/model')); } catch { /* the program was stopped */ } }, 1000);
  };
  show(await api('GET', '/api/model'));
  return el;
}
async function searchPage() {
  const ps = new URLSearchParams(route().q);
  const q = ps.get('q') || '', at = ps.get('at') || '';
  const on = h('input', { type: 'date', 'aria-label': 'As it was on', value: at, 'data-at': '', onchange: () => { location.hash = `#knowledge/search?q=${enc(q)}${on.value ? `&at=${on.value}` : ''}`; } });
  const [xs, lent, model] = await Promise.all([api('GET', `/api/search?q=${enc(q)}${at ? `&at=${enc(at)}` : ''}`), at ? [] : api('GET', `/api/borrowed?q=${enc(q)}`), modelCard()]);
  shell([knowledgeTabs(''), h('h2', {}, `Results for "${q}"`), h('p', { class: 'row muted small' }, h('label', {}, 'As it was on ', on), at ? 'Only facts: notes have no past here.' : null), xs.length ? xs.map((x) => h('article', { class: 'fact', 'data-hit': `${x.kind}` },
    x.kind === 'part' ? h('div', {}, h('a', { href: `#knowledge/doc/${x.doc}` }, x.title), x.heading && x.heading !== x.title ? h('span', { class: 'muted' }, ` › ${x.heading}`) : null) : null,
    h('div', { class: 't' }, marked(x.text.length > 600 ? `${x.text.slice(0, 600)}…` : x.text, q)),
    h('div', { class: 'm' }, x.kind === 'fact' ? h('span', { class: 'key' }, `F${x.id}`) : null, h('a', { href: treeHref(x.topic) }, x.topicTitle), x.said ? h('span', {}, `${x.said} said it`) : null, x.from || x.to ? h('span', {}, [x.from ? `from ${dayText(x.from)}` : '', x.to ? `until ${dayText(x.to)}` : ''].filter(Boolean).join(' ')) : null, x.doubt ? h('span', { class: 'pill you', title: x.doubt.why }, 'in doubt') : null, x.status === 'proposed' ? h('span', { class: 'pill you' }, 'to review') : null))) : h('div', { class: 'zero' }, h('h3', {}, 'Nothing found'), h('p', {}, 'Try other words, or connect the folder where your notes are.'), h('a', { class: 'btn', href: '#knowledge/folders' }, 'Connect a folder')),
    lent.length ? h('section', { 'data-lent': '' }, h('h2', {}, 'From connectors'), h('p', { class: 'muted small', style: 'margin:0 0 8px' }, 'What other people published. Your own facts count more.'), lent.map((x) => lentCard(x, q))) : null, model.dataset.model === 'on' ? null : model]);
}
async function docPage(id) {
  const d = await api('GET', `/api/docs/${enc(id)}`);
  // the button takes the selection away, so it is kept while it is made
  let picked = '';
  const pick = () => {
    const s = getSelection();
    if (!s.rangeCount || !s.getRangeAt(0).intersectsNode(body)) return;
    // three clicks on the last paragraph select a little past the note
    const r = s.getRangeAt(0).cloneRange(), whole = body.contains(r.startContainer) && body.contains(r.endContainer);
    if (!body.contains(r.startContainer)) r.setStart(body, 0);
    if (!body.contains(r.endContainer)) r.setEnd(body, body.childNodes.length);
    picked = (whole ? s : r).toString().trim() || picked;
  };
  const make = () => {
    if (!picked) return toast('First select the sentence in the note that says it');
    const text = h('textarea', { 'aria-label': 'The fact', 'data-made': '' }, picked.replace(/\s+/g, ' '));
    const more = claimFields({ said: '' });
    const quote = picked;
    return ask('Make a fact', [field('The fact, one plain statement', text), h('p', { class: 'muted', style: 'margin:0' }, `It rests on this note: “${quote.length > 200 ? `${quote.slice(0, 200)}…` : quote}”. If the note no longer says it, you are asked.`), more.el], 'Add fact', async () => {
      const v = more.value();
      const f = await api('POST', '/api/facts', { topic: d.topic, text: text.value, ...v, basis: [{ note: d.id, quote }, ...(v.basis || [])] });
      toast(f.duplicate ? `Known already as F${f.id}; its ground is added` : 'Fact added'); return f;
    });
  };
  const body = h('div', { onmouseup: pick, onkeyup: pick, ontouchend: () => setTimeout(pick) }, d.items.map((x) => [x.heading ? h('h3', {}, x.heading) : null, h('div', { class: 'part' }, x.text)]));
  shell([knowledgeTabs(''), h('div', { class: 'kcrumb' }, h('a', { href: treeHref(d.topic) }, 'Its topic')), h('h1', {}, d.title), h('p', { class: 'muted' }, `${d.path} · read ${when(d.read)}. Change it in its folder; it is read again within 15 seconds.`),
    h('button', { type: 'button', class: 'btn', 'data-make-fact': '', onpointerdown: pick, onclick: make }, 'Make a fact from the selection'), body]);
}
async function foldersPage() {
  const [fs, v, model] = await Promise.all([api('GET', '/api/folders'), api('GET', '/api/knowledge'), modelCard()]);
  const nodes = factNodes(v.nodes);
  const names = new Map(nodes.map((n) => [keyOf(n.id), n.label]));
  const dir = h('input', { type: 'text', placeholder: '/Users/you/notes', 'aria-label': 'Folder', required: '', spellcheck: 'false', 'data-folder': '' });
  const sel = topicSelect(nodes, 'root:memory', 'Topic');
  const go = h('button', { type: 'submit', class: 'btn pri' }, 'Connect folder');
  shell([knowledgeTabs('folders'), h('p', { class: 'sub', style: 'margin-bottom:14px' }, 'Markdown and text files are read from these folders and kept in step. The files are never changed.'),
    fs.map((f) => h('div', { class: 'card', 'data-folder-row': f.id }, h('b', { style: 'overflow-wrap:anywhere' }, f.dir), h('div', { class: 'fact-m muted small' }, `${many(f.files, 'file')} · in ${names.get(f.topic) || f.topic}`), f.problem ? h('p', { class: 'kill' }, `Not read now: ${f.problem}. What was read before is kept.`) : null,
      h('button', { type: 'button', class: 'linkish', onclick: () => ask('Disconnect this folder?', h('p', { style: 'margin:0' }, `Its ${many(f.files, 'file')} leave the memory. The files on disk stay.`), 'Disconnect', () => api('POST', `/api/folders/${f.id}/remove`)) }, 'Disconnect'))),
    h('form', { class: 'card form', onsubmit: (e) => { e.preventDefault(); act(go, () => api('POST', '/api/folders', { dir: dir.value.trim(), topic: keyOf(sel.value) }), (r) => `${many(r.added, 'file')} read${r.masked ? `, ${many(r.masked, 'secret-looking part')} masked` : ''}${r.skipped ? `, ${r.skipped} skipped` : ''}`); } },
      h('label', {}, h('span', { class: 'lbl', style: 'display:block' }, 'Folder on this machine (the full path)'), dir), h('label', {}, h('span', { class: 'lbl', style: 'display:block' }, 'Its notes go to'), sel), h('div', {}, go)), model]);
  dir.style.width = '100%';
}
// ---------------------------------------------------------------- connectors: what other people know, and what you publish
const inTopic = (nodes, run) => { const sel = topicSelect(nodes, 'root:memory', 'Topic'); return [sel, () => run(keyOf(sel.value))]; };
/** Copies a borrowed item among the person's own facts. */
function makeMine(x) {
  api('GET', '/api/knowledge').then((v) => {
    const [sel, go] = inTopic(factNodes(v.nodes), (topic) => api('POST', `/api/borrowed/${x.id}/mine`, { topic }));
    ask('Make it mine', [h('p', { style: 'margin:0' }, x.text), h('label', {}, 'Topic ', sel), h('p', { class: 'muted small', style: 'margin:0' }, 'It becomes a fact of yours. If its publisher changes it or takes it back, you are asked; nothing changes by itself.')], 'Make it mine', async () => { const f = await go(); toast(f.duplicate ? `Known already as F${f.id}; its ground is added` : `Yours now, as F${f.id}`); return f; });
  }).catch((e) => toast(e.message));
}
function lentCard(x, q) {
  const span = [x.from ? `from ${dayText(x.from)}` : '', x.to ? `until ${dayText(x.to)}` : ''].filter(Boolean).join(' ');
  return h('article', { class: `fact lent${x.gone ? ' retired' : ''}`, 'data-borrowed': x.id },
    h('div', { class: 't' }, q ? marked(x.text, q) : x.text),
    h('div', { class: 'm' }, h('span', { class: 'key' }, `B${x.id}`), x.source ? h('a', { href: `#knowledge/connector/${x.conn}`, class: 'pill' }, `${x.sourceTitle} · ${x.source.split('/')[0]}`) : null, x.topicTitle ? h('span', {}, x.topicTitle) : null, x.said ? h('span', {}, `${x.said} said it`) : null, span ? h('span', {}, span) : null,
      (x.mine || []).length ? h('span', { class: 'pill ok' }, `yours as ${x.mine.map((f) => `F${f}`).join(', ')}`) : x.gone ? null : h('button', { type: 'button', class: 'linkish', 'data-mine': '', onclick: () => makeMine(x) }, 'Make it mine')),
    (x.basis || []).length ? h('ul', { class: 'grounds' }, x.basis.map((g) => h('li', {}, g.link ? ground(g) : `“${g.quote}” (${g.title || 'a note'})`))) : null,
    x.gone ? h('p', { class: 'muted small', style: 'margin:6px 0 0' }, `Taken back: ${x.gone}.`) : null,
    x.beside ? h('p', { class: 'small', style: 'margin:6px 0 0', 'data-beside': '' }, h('span', { class: 'muted' }, 'Your own: '), h('a', { href: treeHref(x.beside.topic), class: 'key' }, `F${x.beside.id}`), ' ', x.beside.text) : null,
    (x.history || []).length ? h('details', { class: 'small' }, h('summary', {}, 'Earlier'), x.history.slice().reverse().map((e) => h('div', { class: 'muted' }, `${when(e.at)} · ${e.action}: ${e.text}`))) : null);
}
const bullets = (label, xs) => h('div', {}, h('span', { class: 'lbl' }, label), h('ul', { class: 'plain' }, xs.map((x) => h('li', {}, x))));
/** The start of a key, enough to compare by eye. */
const shortKey = (k) => k.replace('ed25519:', '').slice(0, 16).replace(/(.{4})(?=.)/g, '$1 ');
/** What a chosen file holds and what it would do; connected only after the person says so. */
async function chooseConnector(file) {
  if (!file) return;
  let text, v;
  try { if (file.size > 5 * 1024 * 1024) throw new Error('The file is larger than 5 MB'); text = await file.text(); v = await api('POST', '/api/connectors/check', { file: text }); } catch (e) { toast(e.message); return; }
  if (!v.ok) {
    ask('This file is refused', h('ul', { class: 'plain', 'data-refused': '' }, v.problems.map((x) => h('li', {}, x))), 'Close', async () => ({}));
    return;
  }
  const agree = h('input', { type: 'checkbox', 'data-agree': '' });
  const same = v.have === v.version;
  ask(v.have ? `Update "${v.title}"` : `Connect "${v.title}"`, [
    h('p', { class: 'muted', style: 'margin:0' }, `${v.name} · version ${v.version}${v.have ? ` (you have ${v.have})` : ''} · ${many(v.items, 'item')} · ${v.language} · licence: ${v.licence}`),
    bullets('For', v.solves), bullets('Not for', v.not_for),
    v.have ? h('div', {}, h('span', { class: 'lbl' }, 'What changes'), h('p', { style: 'margin:0' }, same ? 'Nothing: you have this version.' : `${v.added} new, ${v.changed.length} changed, ${v.gone.length} taken back.`), v.changed.slice(0, 20).map((c) => h('p', { class: 'small', style: 'margin:6px 0 0' }, h('del', {}, c.old), h('br'), c.text)), v.gone.slice(0, 20).map((g) => h('p', { class: 'small', style: 'margin:6px 0 0' }, h('del', {}, g))))
      : h('div', {}, h('span', { class: 'lbl' }, 'The first of its items'), h('ul', { class: 'plain' }, v.first.map((x) => h('li', {}, x.text)))),
    v.notes.length ? h('div', { class: 'small muted' }, v.notes.map((x) => h('p', { style: 'margin:0 0 4px' }, x))) : null,
    h('p', { class: 'small muted', style: 'margin:0' }, `Signed with the key ${shortKey(v.key)}. The signature shows that nobody changed the file; it does not show who the publisher is, or that they are right.`),
    v.otherKey ? h('label', { class: 'kill' }, agree, `${v.name.split('/')[0]} signed with another key until now (${shortKey(v.otherKey)}). I have checked with the publisher that the new one is theirs`) : null],
  v.have ? 'Update' : 'Connect', async () => {
    if (v.otherKey && !agree.checked) throw new Error('First agree to the new key, or cancel');
    const c = await api('POST', '/api/connectors', { file: text, ...(v.otherKey ? { key: v.key } : {}) });
    toast(`${c.title}: version ${c.version} is connected`); return c;
  });
}
async function connectorsPage() {
  const { connectors, published } = await api('GET', '/api/connectors');
  const file = h('input', { type: 'file', accept: '.json,application/json', 'aria-label': 'A connector file', 'data-connector-file': '', onchange: () => { chooseConnector(file.files[0]); file.value = ''; } });
  shell([knowledgeTabs('connectors'), h('p', { class: 'sub', style: 'margin-bottom:14px' }, 'Knowledge other people publish for a problem. It is found beside your own facts with its publisher\'s name on it, and it never becomes one of them unless you say so. A connector is a file of texts: nothing in it runs.'),
    connectors.map((c) => h('div', { class: 'card', 'data-connector': c.name }, h('a', { href: `#knowledge/connector/${c.id}` }, h('b', {}, c.title)), c.paused ? h('span', { class: 'pill', style: 'margin-left:8px' }, 'paused') : null,
      h('div', { class: 'muted small' }, `${c.name} · version ${c.version} · ${many(c.items, 'item')} · since ${when(c.added)}`), h('div', { class: 'small', style: 'margin-top:4px' }, c.solves[0]))),
    h('div', { class: 'card form' }, h('label', {}, h('span', { class: 'lbl', style: 'display:block' }, connectors.length ? 'Connect another one, or a newer version: choose its file' : 'Connect one: choose its file'), file)),
    h('h2', {}, 'Published by you'), published.made.length ? published.made.map((m) => h('div', { class: 'card', 'data-published': m.name }, h('b', {}, m.about.title || m.name), h('div', { class: 'muted small' }, `${m.name} · version ${m.version} · ${when(m.at)}`),
      h('div', { class: 'row', style: 'margin-top:8px' }, h('a', { class: 'btn', href: `#knowledge/publish/${enc(m.topic)}` }, 'Make the next version'), h('button', { type: 'button', class: 'btn', onclick: async () => { try { save(await api('GET', `/api/packages/${m.id}`)); } catch (e) { toast(e.message); } } }, 'Save its file again')))) : h('p', { class: 'muted' }, 'Nothing yet. Open a topic and choose Publish.'),
    published.key ? h('p', { class: 'muted small' }, `You publish as ${published.publisher}, with the key ${shortKey(published.key)}. The secret part is in ${published.keyFile}: keep a copy of it in a safe place and give it to nobody. Without it your readers cannot get updates from you; with it anybody can sign as you.`) : null]);
}
async function connectorPage(id) {
  const c = await api('GET', `/api/connectors/${enc(id)}`);
  const live = c.items.filter((x) => !x.gone), gone = c.items.filter((x) => x.gone);
  const set = (body, said) => (e) => act(e.currentTarget, () => api('POST', `/api/connectors/${c.id}`, body), said);
  const isOff = (k) => c.off.some((o) => k === o || k.startsWith(`${o}/`));
  const groups = ['', ...c.topics.map((t) => t.key)].map((k) => ({ k, title: (c.topics.find((t) => t.key === k) || {}).title, xs: live.filter((x) => x.topic === k) })).filter((g) => g.xs.length);
  shell([knowledgeTabs(''), h('div', { class: 'kcrumb' }, h('a', { href: '#knowledge/connectors' }, 'All connectors')), h('h1', {}, c.title),
    h('p', { class: 'muted' }, `${c.name} · version ${c.version}, made ${dayText(c.made)} · licence: ${c.licence} · key ${shortKey(c.key)}`),
    h('div', { class: 'row', style: 'margin-bottom:14px' }, h('button', { type: 'button', class: 'btn', 'data-pause': '', onclick: set({ paused: !c.paused }, c.paused ? 'In use again' : 'Paused: it is not searched') }, c.paused ? 'Use it again' : 'Pause'),
      h('button', { type: 'button', class: 'btn bad', 'data-disconnect': '', onclick: () => ask('Remove this connector?', h('p', { style: 'margin:0' }, `Its ${many(live.length, 'item')} leave the memory. Your own facts stay, also those you made from it.`), 'Remove', async () => { const r = await api('POST', `/api/connectors/${c.id}/remove`); location.hash = '#knowledge/connectors'; return r; }, 'bad') }, 'Remove')),
    c.paused ? h('p', { class: 'kill' }, 'Paused: neither the search nor an AI finds it.') : null,
    h('div', { class: 'card' }, bullets('For', c.solves), bullets('Not for', c.not_for)),
    groups.map((g) => h('section', {}, h('h3', { class: 'row' }, g.title || 'Without a topic', g.k ? h('button', { type: 'button', class: 'linkish small', 'data-off': g.k, onclick: set({ off: isOff(g.k) ? c.off.filter((o) => g.k !== o && !g.k.startsWith(`${o}/`)) : [...c.off, g.k] }, isOff(g.k) ? 'Used again' : 'Not used any more') }, isOff(g.k) ? 'Not used. Use it' : 'Do not use this topic') : null), h('div', { style: isOff(g.k) ? 'opacity:.55' : null }, g.xs.map((x) => lentCard(x))))),
    gone.length ? h('details', {}, h('summary', {}, `Taken back by the publisher (${gone.length})`), gone.map((x) => lentCard(x))) : null]);
}
function save(v) {
  const a = h('a', { href: URL.createObjectURL(new Blob([v.file], { type: 'application/json' })), download: v.name });
  a.click(); setTimeout(() => URL.revokeObjectURL(a.href), 5000);
}
/** A topic as a package: what the person says about it, then everything that would leave the machine, then the signature. */
async function publishPage(key) {
  const [topic, { published }] = await Promise.all([api('GET', `/api/topic?key=${enc(key)}`), api('GET', '/api/connectors')]);
  const last = published.made.filter((m) => m.topic === key).sort((a, b) => b.at - a.at)[0];
  const old = last ? last.about : { title: topic.title, publisher: published.publisher || '', language: 'en', licence: 'For your own use', solves: [], not_for: [], trial: [], name: '', author: '' };
  const leave = new Set(last ? last.leave : []);
  const one = (name, value, attrs) => h('input', { type: 'text', name, value, 'aria-label': name, style: ['publisher', 'name', 'language'].includes(name) ? null : 'width:100%', ...attrs });
  const area = (name, xs, hint) => h('textarea', { name, 'aria-label': name, placeholder: hint, rows: 3 }, xs.join('\n'));
  const f = {
    title: one('title', old.title, { maxlength: 120 }), publisher: one('publisher', published.publisher || old.publisher, { placeholder: 'anna', disabled: !!published.publisher }), name: one('name', old.name, { placeholder: 'returning-customers', disabled: !!last }),
    language: one('language', old.language, { placeholder: 'en' }), licence: one('licence', old.licence, { maxlength: 300 }), author: one('author', old.author, { placeholder: 'Anna' }),
    solves: area('solves', old.solves, 'Customers come once and do not return'), not_for: area('not_for', old.not_for, 'Online shops'), trial: area('trial', old.trial, 'Whom do I write to first? = F12, F13'),
  };
  const about = () => { const split = (e) => e.value.split('\n').filter((x) => x.trim()); return { ...Object.fromEntries(['title', 'publisher', 'name', 'language', 'licence', 'author'].map((k) => [k, f[k].value.trim()])), solves: split(f.solves), not_for: split(f.not_for), trial: split(f.trial) }; };
  const out = h('div', { 'data-draft': '' });
  const stale = () => out.replaceChildren();
  const box = (id, on) => h('input', { type: 'checkbox', checked: on, 'aria-label': `F${id} goes along`, 'data-take': id, onchange: (e) => { if (e.currentTarget.checked) leave.delete(id); else leave.add(id); look(); } });
  let asked = 0;
  async function look() {
    const mine = ++asked, what = { topic: key, about: about(), leave: [...leave] };
    let d; try { d = await api('POST', '/api/packages/draft', what); } catch (e) { toast(e.message); return; }
    if (mine !== asked) return;
    const names = [...new Set(d.pack.items.map((x) => x.said).filter(Boolean))], notes = new Map(d.pack.notes.map((n) => [n.key, n.title])), topics = new Map(d.pack.topics.map((t) => [t.key, t.title]));
    const chosen = d.left.filter((x) => x.chosen), others = d.left.filter((x) => !x.chosen);
    const state = { new: 'new', changed: 'changed', same: '' };
    const sign = h('button', { type: 'button', class: 'btn pri', 'data-sign': '', disabled: d.problems.length > 0, onclick: async () => {
      sign.disabled = true;
      try { const v = await api('POST', '/api/packages', { ...what, seen: d.seen }); save(v); toast(`${v.name} is signed and saved`); location.hash = '#knowledge/connectors'; } catch (e) { toast(e.message); sign.disabled = false; }
    } }, `Sign and save version ${d.pack.version}`);
    out.replaceChildren(h('div', {}, h('h2', {}, `This would leave your machine: version ${d.pack.version}`),
      h('p', {}, `${many(d.pack.items.length, 'fact')}${d.pack.topics.length ? ` in ${many(d.pack.topics.length, 'topic')}` : ''}${d.pack.notes.length ? `, and the title and quoted sentences of ${many(d.pack.notes.length, 'note')}` : ''}. Whoever has the file can read and copy all of it.`),
      names.length ? h('p', { class: 'kill', 'data-names': '' }, `It names people: ${names.join(', ')}. Do they agree to that?`) : null,
      d.problems.length ? h('div', { class: 'kill', 'data-problems': '' }, h('b', {}, 'Not ready yet'), h('ul', { class: 'plain' }, d.problems.map((x) => h('li', {}, x)))) : null,
      d.notes.map((x) => h('p', { class: 'muted small', style: 'margin:4px 0' }, x)),
      d.pack.items.map((x, i) => { const r = d.items[i]; return h('article', { class: 'fact', 'data-goes': r.id }, h('label', { class: 'take' }, box(r.id, true), h('span', { class: 't' }, r.old ? h('del', {}, r.old) : null, x.text)),
        h('div', { class: 'm' }, h('span', { class: 'key' }, `F${r.id}`), x.topic ? h('span', {}, topics.get(x.topic)) : null, state[r.state] && d.pack.version > 1 ? h('span', { class: 'pill ok' }, state[r.state]) : null, x.said ? h('span', { class: 'pill you' }, `${x.said} said it`) : null, x.from || x.to ? h('span', {}, [x.from ? `from ${dayText(x.from)}` : '', x.to ? `until ${dayText(x.to)}` : ''].filter(Boolean).join(' ')) : null),
        x.basis && x.basis.length ? h('ul', { class: 'grounds' }, x.basis.map((g) => h('li', {}, g.link || `“${g.quote}” (${notes.get(g.note)})`))) : null); }),
      d.pack.withdrawn && d.pack.withdrawn.length ? h('p', {}, `${many(d.pack.withdrawn.length, 'item')} of earlier versions taken back.`) : null,
      chosen.length ? [h('h3', {}, 'You left out'), chosen.map((x) => h('label', { class: 'take', 'data-left': x.id }, box(x.id, false), h('span', {}, x.text)))] : null,
      others.length ? h('details', {}, h('summary', {}, `${many(others.length, 'fact')} of this topic stay here`), h('ul', { class: 'plain' }, others.map((x) => h('li', {}, `F${x.id} ${x.text} · ${x.why}`)))) : null,
      h('div', { class: 'row', style: 'margin-top:14px' }, sign)));
  }
  for (const e of Object.values(f)) e.addEventListener('input', () => { asked++; stale(); });
  shell([knowledgeTabs(''), h('div', { class: 'kcrumb' }, h('a', { href: treeHref(key) }, topic.title)), h('h1', {}, `Publish "${topic.title}"`),
    h('p', { class: 'sub', style: 'margin-bottom:14px' }, 'Makes one signed file of the confirmed facts of this topic and those under it. Nothing is sent anywhere: you give the file to whom you like.'),
    h('form', { class: 'form', 'data-keep': '', onsubmit: (e) => { e.preventDefault(); look(); } },
      field('Title', f.title), field('Which problems it solves, in the words of the person who has them; one a line', f.solves), field('What it is not for; one a line', f.not_for),
      h('div', { class: 'row' }, field('You publish as (small Latin letters)', f.publisher), field('Name of the package', f.name), field('Language', f.language)),
      field('What a reader may do with it', f.licence), field('Your name, put on what you said yourself (may stay empty)', f.author),
      h('details', { class: 'more' }, h('summary', {}, 'Questions it must answer'), field('One a line, with the facts an answer needs: question = F12, F13', f.trial)),
      h('div', {}, h('button', { type: 'submit', class: 'btn pri', 'data-look': '' }, 'Show what would leave my machine'))), out]);
}

function connectPage() {
  const url = `${location.origin}/mcp`;
  shell([knowledgeTabs('connect'), h('p', { class: 'sub' }, 'An AI on this machine reads your memory over MCP. It can search everything; what it writes waits for you under To review.'),
    h('h3', {}, 'Claude Code'), h('pre', {}, `claude mcp add --transport http --scope user memory ${url}`),
    h('h3', {}, 'Codex'), h('p', { class: 'muted small', style: 'margin:0' }, 'In ~/.codex/config.toml'), h('pre', {}, `[mcp_servers.memory]\nurl = "${url}"`),
    h('h3', {}, 'Gemini CLI'), h('p', { class: 'muted small', style: 'margin:0' }, 'In ~/.gemini/settings.json'), h('pre', {}, JSON.stringify({ mcpServers: { memory: { httpUrl: url } } }, null, 2)),
    h('h3', {}, 'VS Code Copilot, and others that take an HTTP address'), h('p', { class: 'muted small', style: 'margin:0' }, 'For VS Code in ~/.copilot/mcp-config.json'), h('pre', {}, JSON.stringify({ mcpServers: { memory: { type: 'http', url } } }, null, 2)),
    h('h3', {}, 'Claude Desktop, and others that only start a command'), h('p', { class: 'muted small', style: 'margin:0' }, 'In claude_desktop_config.json (Settings, Developer, Edit Config), with the full path of kurwa. kurwa ui must be running.'), h('pre', {}, JSON.stringify({ mcpServers: { memory: { command: '/full/path/to/kurwa', args: ['ui', '--stdio', '--port', location.port] } } }, null, 2)),
    h('h3', {}, 'So that it uses the memory by itself'), h('p', { class: 'muted small', style: 'margin:0' }, 'In its standing instructions (CLAUDE.md for Claude Code, AGENTS.md for Codex)'), h('pre', {}, 'Before you answer about my work, projects or decisions, search the memory with key words in Russian and English. Propose lasting new facts with remember.'),
    h('p', { class: 'muted small' }, 'Any program running on this machine can reach this address. What the AI reads goes to that AI\'s provider.')]);
}
async function nodePage(kind, name) { const { el } = await knodeBody(kind, name); shell([knowledgeTabs(''), el]); }

let seen = 0, drawing = null, turn = 0, last = Promise.resolve();
/** One view at a time, and only the newest that was asked for: a slow one never lands on top of a later one. */
function draw() {
  const mine = ++turn;
  last = last.then(() => (mine === turn ? drawNow() : undefined));
  return last;
}
async function drawNow() {
  const { view, arg = '' } = route();
  if (view !== 'knowledge' || !arg) return history.replaceState(null, '', '#knowledge/tree'), drawNow();
  const [p, ...rest] = arg.split('/');
  try {
    await loadKnowledgeCount();
    if (p === 'tree') await window.dopKTree.view('tree');
    else if (p === 'review') await reviewPage();
    else if (p === 'folders') await foldersPage();
    else if (p === 'connectors') await connectorsPage();
    else if (p === 'connector') await connectorPage(rest[0]);
    else if (p === 'publish') await publishPage(rest.join('/'));
    else if (p === 'connect') connectPage();
    else if (p === 'search') await searchPage();
    else if (p === 'doc') await docPage(rest[0]);
    else if (p === 'node') await nodePage(rest[0], rest.slice(1).join('/'));
    else { location.hash = '#knowledge/tree'; return undefined; }
    paintCount();
  } catch (e) { shell([knowledgeTabs(''), h('div', { class: 'kill' }, e.message)]); }
  return undefined;
}
addEventListener('hashchange', () => { live = false; scrollTo(0, 0); draw(); });
// what an AI or a folder changed shows by itself, but never under the person's hands
setInterval(async () => {
  if (document.hidden || drawing) return;
  drawing = (async () => {
    const r = await api('GET', '/api/rev').catch(() => null);
    if (!r || r.rev === seen) return;
    const a = document.activeElement;
    review = r.review; paintCount();
    if (document.querySelector('dialog[open], [data-keep]') || (a && a.closest('main') && a.closest('input,textarea,select'))) return;
    live = true;
    try { await draw(); } finally { live = false; }
  })().finally(() => { drawing = null; });
}, 3000);
addEventListener('DOMContentLoaded', () => draw());
