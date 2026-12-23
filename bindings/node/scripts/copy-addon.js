// Copy the built library next to index.js as kurwa.<platform>-<arch>.node.
const { copyFileSync } = require('node:fs');
const { join } = require('node:path');
const ext = process.platform === 'darwin' ? 'dylib' : process.platform === 'win32' ? 'dll' : 'so';
const lib = process.platform === 'win32' ? 'kurwa_node' : 'libkurwa_node';
const target = process.env.CARGO_TARGET_DIR || join(__dirname, '..', '..', '..', 'target');
copyFileSync(join(target, 'release', `${lib}.${ext}`), join(__dirname, '..', `kurwa.${process.platform}-${process.arch}.node`));
