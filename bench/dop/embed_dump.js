// Vectors of a fixed set of texts from the embedded model, as JSON (input of embed_parity.py).
const { mkdtempSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { Store } = require('../../bindings/node');
const s = Store.open(mkdtempSync(join(tmpdir(), 'kw-')), { durability: 'never' });
s.loadEmbedder(process.argv[2]);
const texts = [
  'Restart the Gitea service with systemctl on the git host.',
  'Certificates are renewed by certbot every month; the cron job runs at 03:00 UTC.',
  "Don't deploy on Fridays! Ask #ops first.",
  'The CI runner "builder-2" has 6 cores, 24 GB RAM and runs Docker 29.',
  'Logs of the api live in Loki: {app="api"} |= "error"',
  'Café déjà vu: naïve résumé coöperation',
  'kubectl -n ops rollout restart deploy/core',
  'PostgreSQL 16 → 17 upgrade: pg_upgrade --link, then ANALYZE.',
  'Ключи хранятся в Vault, путь secret/data/app.',
  '日本語のテキストも少し',
  'a'.repeat(150) + ' supercalifragilisticexpialidocious',
  'x'.repeat(4000),
  '',
  'URL https://example.com/a/b?c=d&e=f#g and e-mail ops@example.com',
  'Tabs\tand\nnew lines\r\n and   spaces',
];
console.log(JSON.stringify(texts.map((text) => ({ text, vector: Array.from(s.embed(text)) }))));
