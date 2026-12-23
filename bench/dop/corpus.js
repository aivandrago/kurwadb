// A synthetic knowledge base in the shape measured on a live devops-operator install (2026-12-20):
// 110 facts of ~180 characters on 25 nodes, 551 document chunks of ~1 870 characters, 4 575 audit rows of ~440 bytes.
// No real text: words are drawn from an operations vocabulary with a fixed seed, so every run sees the same data.
'use strict';
const WORDS = (`deploy rollout restart service cluster node pod container image registry tag release version build pipeline runner job
  stage cache artifact helm chart values namespace ingress certificate tls renew expiry dns record zone proxy nginx upstream timeout retry
  backoff alert alertmanager prometheus metric query dashboard grafana loki logs trace latency error rate budget quota limit memory cpu disk
  volume snapshot backup restore database postgres migration schema index replica primary failover lease lock secret vault token rotate
  credential ssh key host server vm network firewall port route subnet gateway terraform plan apply state module provider account region
  bucket storage object queue worker cron schedule ticket incident postmortem runbook owner team approval review merge branch commit repo
  monitor probe health check readiness liveness scale autoscaler replica shard partition throughput sync async webhook api endpoint client
  library dependency upgrade patch vulnerability scan policy audit compliance cost spend invoice daily weekly monthly staging production sandbox`).split(/\s+/).filter(Boolean);
const GLUE = ['the', 'a', 'to', 'of', 'on', 'in', 'with', 'after', 'before', 'when', 'is', 'and', 'for', 'by', 'from'];

function rng(seed) { let s = seed >>> 0; return () => ((s = (s * 1664525 + 1013904223) >>> 0) / 2 ** 32); }

function sentence(r, n) {
  const w = [];
  for (let i = 0; i < n; i++) w.push(r() < 0.3 ? GLUE[Math.floor(r() * GLUE.length)] : WORDS[Math.floor(r() * WORDS.length)]);
  const s = w.join(' ');
  return s[0].toUpperCase() + s.slice(1) + '.';
}
function text(r, chars) { let t = ''; while (t.length < chars) t += (t ? ' ' : '') + sentence(r, 6 + Math.floor(r() * 10)); return t.slice(0, chars); }

function corpus(scale = 1) {
  const r = rng(42 + scale);
  const nNodes = scale >= 100 ? 150 : scale >= 10 ? 60 : 25;
  const nodes = Array.from({ length: nNodes }, (_, i) => (i < 3 ? `org:team-${i}` : `service:svc-${i}`));
  const facts = Array.from({ length: 110 * scale }, () => ({ node: nodes[Math.floor(r() * nodes.length)], text: text(r, 120 + Math.floor(r() * 120)) }));
  const chunks = Array.from({ length: 551 * scale }, (_, i) => ({ id: i + 1, node: nodes[3 + Math.floor(r() * (nodes.length - 3))], service: 'svc', path: `docs/f${i % 97}.md`, heading: sentence(r, 4), text: text(r, 1500 + Math.floor(r() * 800)) }));
  const queries = Array.from({ length: 64 }, () => sentence(r, 3 + Math.floor(r() * 5)));
  const auditData = (i) => { const q = rng(i); return { tool: WORDS[i % WORDS.length], ms: Math.floor(q() * 900), ok: q() > 0.1, note: text(q, 220 + Math.floor(q() * 240)) }; };
  return { nodes, facts, chunks, queries, audit: 4575 * scale, auditData };
}
module.exports = { corpus };
