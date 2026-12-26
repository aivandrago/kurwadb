// The runtime alone, for the baselines: RSS of a bare Node process and its CPU over the idle window.
'use strict';
const L = require('./lib');
const idle = Number(process.argv[process.argv.indexOf('--idle') + 1] || 60);
(async () => { const s = L.procStatus(); await L.sleep(idle * 1000); console.log(JSON.stringify({ engine: 'node-bare', runtime: `node ${process.version}`, rssMb: s.rssMb, threads: s.threads, idleCpuMs: L.procStatus().cpuMs - s.cpuMs, idleS: idle })); })();
