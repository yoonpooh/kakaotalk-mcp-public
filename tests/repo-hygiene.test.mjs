import test from 'node:test';
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {existsSync, readFileSync} from 'node:fs';
import {dirname, join} from 'node:path';
import {fileURLToPath} from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const read = path => readFileSync(join(root, path), 'utf8');
let tracked = null;
try { tracked = execFileSync('git', ['ls-files', '-z'], {cwd: root, encoding: 'utf8'}).split('\0').filter(Boolean); } catch {}
const docs = () => tracked.filter(path => path.endsWith('.md'));

// Synthetic room IDs the tests use on purpose; any other long KakaoTalk room ID is a real one.
const SYNTHETIC_ROOM_IDS = new Set(['9007199254740993:0', '9223372036854775808:0']);

test('tracked files hold no real room IDs', {skip: !tracked && 'not a git checkout'}, () => {
  const leaks = [];
  for (const path of tracked) {
    if (path === 'package-lock.json' || !existsSync(join(root, path))) continue;
    const text = read(path);
    for (const [id] of text.matchAll(/\b\d{10,}:\d+\b/g)) if (!SYNTHETIC_ROOM_IDS.has(id)) leaks.push(`${path}: ${id}`);
  }
  assert.deepEqual(leaks, []);
});

test('tracked files hold no credentials, local config or runtime data', {skip: !tracked && 'not a git checkout'}, () => {
  const forbidden = /(^|\/)(\.mcp\.json|\.env(\..*)?|event-exclusions\.json|approved-exclusions\.json|config\.local\.json)$|\.(key|pem|p12|sqlite\w*|db|log)$/;
  assert.deepEqual(tracked.filter(path => forbidden.test(path) && path !== '.env.example'), []);
});

test('the event exclusion template excludes nothing', () => {
  assert.deepEqual(JSON.parse(read('event-exclusions.example.json')), {exclude_room_ids: []});
});

test('relative links in docs resolve', {skip: !tracked && 'not a git checkout'}, () => {
  const broken = [];
  for (const path of docs()) {
    for (const [, target] of read(path).matchAll(/\]\(([^)#\s]+)(?:#[^)]*)?\)/g)) {
      if (/^[a-z]+:/i.test(target)) continue;
      if (!existsSync(join(root, dirname(path), target))) broken.push(`${path}: ${target}`);
    }
  }
  assert.deepEqual(broken, []);
});

test('docs name only tools the server registers', {skip: !tracked && 'not a git checkout'}, () => {
  const server = read('src/server.js'), chat = read('src/chat-tools.mjs');
  const registered = new Set([
    ...[...server.match(/const names = \{([^}]*)\}/)[1].matchAll(/:\s*'([a-z_]+)'/g)].map(m => m[1]),
    ...[...chat.matchAll(/^\s*\['([a-z_]+)',/gm)].map(m => m[1]),
    ...[...server.matchAll(/registerTool\('([a-z_]+)'/g)].map(m => m[1]),
  ]);
  const toolLike = /^(get|list|search|read|download|send|prepare|begin|record|reconcile)_[a-z_]+$/;
  const unknown = [];
  for (const path of docs()) {
    for (const [, name] of read(path).matchAll(/`([a-z_]+)(?:\([^`]*\))?`/g)) if (toolLike.test(name) && !registered.has(name)) unknown.push(`${path}: ${name}`);
  }
  assert.deepEqual(unknown, []);
});
