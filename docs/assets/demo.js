'use strict';
(() => {
  const E = window.NIGHT, $ = (i) => document.getElementById(i), END = 480;
  const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]));
  const clock = (m) => { const v = Math.floor(22 * 60 + m) % 1440; return String(Math.floor(v / 60)).padStart(2, '0') + ':' + String(v % 60).padStart(2, '0'); };
  const usd = (c) => '$' + (c / 100).toFixed(2), of = (t) => E.filter((e) => e.t === t), upto = (a, t) => a.filter((e) => e.m <= t);
  const spend = of('spend'), learn = of('learn'), step = of('step'), rows = of('row'), search = of('search'), end = E[E.length - 1], kill = of('killed')[0], back = of('restart')[0];
  const START = end.facts - learn.filter((l) => l.did !== 'same').length, LIMIT = 5000;
  let t = END, changed = null, timer = 0, check = 0;

  // journal: the same text the engine hashes
  const canon = (r, data) => `{"actor":"agent","at":${r[1]},"data":${data},"kind":${JSON.stringify(r[2])},"prev":"${r[4]}","seq":${r[0]},"task":null}`;
  const sha = async (s) => [...new Uint8Array(await crypto.subtle.digest('SHA-256', new TextEncoder().encode(s)))].map((b) => b.toString(16).padStart(2, '0')).join('');
  const forged = (r) => { const d = JSON.parse(r[3]); if (d.cents) d.cents = 1; else if (d.name) d.name = 'nothing at all'; else d.text = 'Nothing was learned'; return JSON.stringify(d); };
  const dataOf = (r) => (r[0] === changed ? forged(r) : r[3]);
  async function verify(list) {
    let prev = '0'.repeat(64);
    for (const { row: r } of list) { if (r[4] !== prev || await sha(canon(r, dataOf(r))) !== r[5]) return r[0]; prev = r[5]; }
    return 0;
  }
  const words = (r) => { const d = JSON.parse(dataOf(r)); return { 'model.call': () => `Asked a model about “${d.about}”, ${usd(d.cents)}`, 'model.refused': () => `Refused: ${usd(d.cents)} for “${d.about}”`, 'step.done': () => `Step ${d.step} done: ${d.name}`, 'fact.known': () => `Knew already: ${d.text}`, 'fact.new': () => `Learned: ${d.text}`, 'fact.replaces': () => `New version of a fact: ${d.text}`, 'fact.question': () => `Asked a person: ${d.text}` }[r[2]](); };

  function kpi() {
    const s = upto(spend, t), l = upto(learn, t), paid = s.filter((e) => e.ok);
    const v = [[(START + l.filter((e) => e.did !== 'same').length).toLocaleString('en'), 'facts in memory'], [l.filter((e) => e.did === 'same').length, 'repeats not stored'], [usd(paid.length ? paid[paid.length - 1].total : 0), 'spent of $50'], [s.length - paid.length, 'spends refused'], [upto(step, t).filter((e) => e.ok).length, 'steps done, none twice']];
    $('kpi').innerHTML = v.map(([a, b]) => `<div><b>${a}</b><span>${b}</span></div>`).join('');
  }
  function chart() {
    const W = Math.max(280, $('chart').clientWidth), H = 250, x = (m) => 42 + m / END * (W - 58), y = (c) => H - 30 - c / 6000 * (H - 46);
    const s = upto(spend, t), paid = s.filter((e) => e.ok), last = paid.length ? paid[paid.length - 1].total : 0;
    let d = `M${x(0)} ${y(0)}`, area; for (const e of paid) d += `H${x(e.m).toFixed(1)}V${y(e.total).toFixed(1)}`; d += `H${x(t).toFixed(1)}`; area = d + `V${y(0)}H${x(0)}Z`;
    const T = (a, b, c, o = '') => `<text x="${a}" y="${b}" font-size="15" fill="#b9d3d3" ${o}>${c}</text>`;
    $('chart').innerHTML = `<svg width="${W}" height="${H}" viewBox="0 0 ${W} ${H}" role="img" aria-label="Spent by ${clock(t)}: ${usd(last)} of 50 dollars, ${s.length - paid.length} spends refused">`
      + [0, 2000, 4000].map((c) => `<path d="M42 ${y(c)}H${W - 16}" stroke="#2a6373"/>` + T(34, y(c) + 5, '$' + c / 100, 'text-anchor="end"')).join('')
      + [0, 120, 240, 360, 480].filter((m) => W > 420 || m % 240 === 0).map((m) => T(x(m), H - 6, clock(m), `text-anchor="${m ? m === END ? 'end' : 'middle' : 'start'}"`)).join('')
      + `<path d="${area}" fill="#ffb347" opacity=".22"/><path d="${d}" fill="none" stroke="#ffb347" stroke-width="3"/><path d="M42 ${y(LIMIT)}H${W - 16}" stroke="#ff9a76" stroke-width="2.5" stroke-dasharray="8 6"/>` + T(46, y(LIMIT) - 9, 'Limit $50', 'style="fill:#ffc2a3;font-weight:600"')
      + s.filter((e) => !e.ok).map((e) => `<path d="M${x(e.m) - 5} ${y(5500) - 5}l10 10m0-10l-10 10" stroke="#ff9a76" stroke-width="3"/>`).join('')
      + (t >= kill.m ? `<path d="M${x(kill.m)} ${y(0)}V${y(4300)}" stroke="#fff6e3" stroke-width="2" stroke-dasharray="3 5"/>` + T(x(kill.m) - 7, y(4000), 'killed', 'text-anchor="end" style="fill:#fff6e3"') : '')
      + '</svg><div class="tip" hidden></div>';
    const tip = $('chart').lastChild, sv = $('chart').firstChild;
    sv.onpointermove = (ev) => { const px = ev.clientX - sv.getBoundingClientRect().left, m = (px - 42) / (W - 58) * END, e = s.filter((q) => q.m <= m).pop(); if (!e || m > t) { tip.hidden = true; return; } tip.hidden = false; tip.innerHTML = `<b>${clock(e.m)}</b> ${e.ok ? '+' + usd(e.cents) : usd(e.cents) + ' refused'}<br>${usd(e.total)} in all`; tip.style.left = Math.min(W - tip.offsetWidth, Math.max(0, px + 12)) + 'px'; };
    sv.onpointerleave = () => { tip.hidden = true; };
  }
  const VERDICT = { same: 'The same fact. Not stored again.', new: 'New. Stored.', replaces: 'A newer version. Stored; the old one is there to be retired.', ask: 'Close, but it says something else. A person is asked.' };
  function known() {
    const l = upto(learn, t), e = l[l.length - 1], i = l.length;
    $('close').innerHTML = (e ? `<div class="said">“${esc(e.text)}”</div>` + (e.close.length ? e.close.map(([a, s]) => `<div class="sc"><b>${s.toFixed(2)}</b><span>${esc(a)}</span><i style="width:${s * 100}%"></i></div>`).join('') : '<p style="margin-top:14px">Nothing close was found.</p>') + `<p class="verdict">${VERDICT[e.did]}</p>` : '<p>Nothing yet tonight.</p>')
      + `<div class="nav2"><button data-l="${i - 2}" ${i < 2 ? 'disabled' : ''}>Earlier</button><button data-l="${i}" ${i >= learn.length ? 'disabled' : ''}>Later</button><span>${i ? clock(e.m) + ', ' : ''}${i} of ${learn.length}</span></div>`;
  }
  async function journal() {
    const list = upto(rows, t), me = ++check; if (changed && !list.some((e) => e.row[0] === changed)) changed = null;
    const bad = await verify(list); if (me !== check) return;
    const st = $('state'); st.className = 'state' + (bad ? ' no' : '');
    st.innerHTML = bad ? `<span>Broken at entry ${bad}: the text no longer gives its fingerprint. ${list.length - bad} later entries cannot be trusted.</span><button data-undo class="go">Put it back</button>` : `<span>${list.length} entries checked. Nothing was changed.</span>`;
    let show = list.slice(-6); if (changed && !show.some((e) => e.row[0] === changed)) { const k = list.findIndex((e) => e.row[0] === changed); show = list.slice(Math.max(0, k - 2), k + 4); }
    $('rows').innerHTML = show.reverse().map(({ m, row: r }) => `<li class="${r[0] === bad ? 'bad' : bad && r[0] > bad ? 'late' : ''}"><time>${clock(m)}</time><span>${esc(words(r))}<code>${r[0]} · ${r[4].slice(0, 6)} → ${r[5].slice(0, 6)}</code></span>${r[0] === changed ? '' : `<button data-c="${r[0]}" aria-label="Change entry ${r[0]}">Change</button>`}</li>`).join('') || '<li>Nothing yet tonight.</li>';
  }
  function steps() {
    const a = [...upto(step, t).map((e) => ({ m: e.m, h: e.ok ? `<span>${e.n}. ${esc(e.name)}</span><span>done</span>` : `<span>${e.n}. ${esc(e.name)}, tried again. Refused: it was done before</span><span></span>`, c: e.ok ? '' : 'kill' })), ...upto([kill], t).map((e) => ({ m: e.m, h: '<span>The process is killed</span><span></span>', c: 'kill' })), ...upto([back], t).map((e) => ({ m: e.m, h: `<span>It starts again. ${e.rows} journal entries are intact, ${usd(e.spent)} is still on the bill</span><span></span>`, c: 'kill' }))].sort((p, q) => p.m - q.m);
    $('step').innerHTML = a.slice(-9).reverse().map((e) => `<li class="${e.c}"><time>${clock(e.m)}</time>${e.h}</li>`).join('') || '<li>Nothing yet tonight.</li>';
  }
  function lat() {
    const v = [['Find by words and meaning', search], ['Look for the same fact', learn], ['Check the limit and spend', spend], ['Finish a step', step]].map(([n, a]) => { const u = upto(a, t).map((e) => e.us).sort((p, q) => p - q); return [n, u.length ? u[Math.floor(u.length / 2)] / 1000 : 0, u.length ? u[u.length - 1] / 1000 : 0]; }), top = Math.max(...v.map((q) => q[1])) || 1;
    $('lat').innerHTML = v.map(([n, x, k]) => `<span>${n}</span><i style="width:${x / top * 100}%"></i><b>${k ? x.toFixed(2) + ` ms<small>slowest ${k.toFixed(1)}</small>` : 'not yet'}</b>`).join('');
  }
  function pack(i) {
    const p = end.packs[i]; $('pick').innerHTML = end.packs.map((q, k) => `<button data-p="${k}" aria-pressed="${k === i}">${q.budget} tokens</button>`).join('');
    $('box').innerHTML = p.items.map(([a, n]) => `<div><span>${esc(a.replace(/ Checked in week.*/, ''))}</span><small>${n} tokens</small></div>`).join('');
    $('packnote').textContent = `${p.tokens} of ${p.budget} tokens used. ${p.dups} near-repeats were left out${p.dropped ? `, and ${p.dropped} more did not fit` : ''}.`;
  }
  function draw() { $('time').value = t; $('time').setAttribute('aria-valuetext', clock(t)); $('clock').textContent = clock(t); kpi(); chart(); known(); journal(); steps(); lat(); }
  const stop = () => { cancelAnimationFrame(timer); timer = 0; $('play').textContent = 'Play'; };
  function play() {
    if (timer) return stop(); if (t >= END) t = 0; changed = null; $('play').textContent = 'Pause'; let last = 0, acc = 0;
    const tick = (now) => { if (last) acc += (now - last) / 1000 * 12; last = now; if (acc >= 1) { t = Math.min(END, t + Math.floor(acc)); acc %= 1; draw(); } if (t >= END) return stop(); timer = requestAnimationFrame(tick); };
    timer = requestAnimationFrame(tick);
  }
  const ref = spend.find((e) => !e.ok), ask = learn.find((e) => e.did === 'ask');
  const J = [['A repeat', learn[1].m, 'known'], ['Two facts disagree', ask.m, 'known'], ['The crash', step.find((e) => !e.ok).m, 'steps'], ['The money runs out', ref.m, 'money']];
  $('jump').innerHTML = J.map(([n, m], i) => `<button data-j="${i}">${clock(m)} ${n}</button>`).join('');
  document.addEventListener('click', (ev) => {
    const b = ev.target.closest('button'); if (!b) return; const d = b.dataset;
    if (b.id === 'play') return play();
    if (d.p) return pack(+d.p);
    stop();
    if (d.j) { const [, m, p] = J[+d.j]; t = m + 0.001; draw(); document.querySelectorAll('.hit').forEach((e) => e.classList.remove('hit')); $(p).classList.add('hit'); $(p).scrollIntoView({ block: 'nearest' }); return; }
    if (d.l) { t = learn[+d.l].m + 0.001; return draw(); }
    if (d.c) { changed = +d.c; return journal(); }
    if ('undo' in d) { changed = null; journal(); }
  });
  $('time').addEventListener('input', () => { stop(); t = +$('time').value; draw(); });
  let rz; addEventListener('resize', () => { clearTimeout(rz); rz = setTimeout(chart, 100); });
  pack(1); draw();
})();
