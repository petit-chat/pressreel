// node --test review/logic.test.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import './logic.js';

const P = globalThis.Pressreel;
const line = (n, extra = {}) =>
  JSON.stringify({ id: `id${n}`, video_url: `https://b.example/v${n}.mp4`, ...extra });

test('ids are the scanner\'s', async () => {
  // SHA-256 of "abc" starts with ba7816bf8f01cfea (batch.rs tests the same).
  assert.equal(await P.idOf('abc'), 'ba7816bf8f01cfea');
});

test('reads a batch, skips bad lines and keeps unknown fields', async () => {
  const text = [line(1, { mine: [1] }), 'not json {', '{"id":"x"}', '', line(1), line(2)].join('\n');
  const { items, errors } = await P.parse(text);
  assert.deepEqual(items.map((i) => i.id), ['id1', 'id2']);
  assert.deepEqual(items[0].mine, [1]);
  assert.deepEqual(errors, ['line 2: not a web address', 'line 3: no video_url']);
  const broken = await P.parse('{"id":');
  assert.deepEqual(broken.errors, ['line 1: not valid JSON']);
});

test('reads a plain list of addresses', async () => {
  const { items, errors } = await P.parse('# my list\r\nhttps://b.example/a.mp4\r\nftp://b.example/x\r\nhttps://b.example/a.mp4\n');
  assert.equal(items.length, 1);
  assert.equal(items[0].id, await P.idOf('https://b.example/a.mp4'));
  assert.deepEqual(errors, ['line 3: not a web address']);
});

test('keep, reject, later and undo', async () => {
  const { items } = await P.parse([1, 2, 3].map((n) => line(n)).join('\n'));
  let s = P.start(items);
  assert.equal(P.current(s), 'id1');
  assert.equal(P.upcoming(s), 'id2');
  s = P.decide(s, 'keep', 't1');
  s = P.later(s);
  assert.deepEqual(s.order, ['id3', 'id2']);
  s = P.decide(s, 'reject', 't2');
  assert.equal(P.left(s), 1);
  // Undo the reject, then the later, then the keep.
  let u = P.undo(s);
  assert.equal(u.undone, 'id3');
  assert.deepEqual(u.session.order, ['id3', 'id2']);
  u = P.undo(u.session);
  assert.equal(u.undone, null, 'later decided nothing');
  assert.deepEqual(u.session.order, ['id2', 'id3']);
  u = P.undo(u.session);
  assert.equal(u.undone, 'id1');
  assert.deepEqual(u.session.order, ['id1', 'id2', 'id3']);
  assert.deepEqual(u.session.decisions, {});
  assert.equal(P.undo(u.session).undone, null, 'nothing left to undo');
  // Later on the last video changes nothing; decide on an empty queue too.
  let one = P.start(items.slice(0, 1));
  assert.equal(P.later(one), one);
  one = P.decide(one, 'keep', 't');
  assert.equal(P.decide(one, 'keep', 't'), one);
  assert.equal(P.decide(P.start(items), 'maybe', 't').order.length, 3);
});

test('a saved session goes on where it stopped', async () => {
  const { items } = await P.parse([1, 2, 3].map((n) => line(n)).join('\n'));
  let s = P.later(P.decide(P.start(items), 'keep', 't'));
  // Saved, reloaded (as JSON), with a new video in the file.
  const saved = JSON.parse(JSON.stringify(s));
  const more = (await P.parse([1, 2, 3, 4].map((n) => line(n)).join('\n'))).items;
  s = P.start(more, saved);
  assert.deepEqual(s.order, ['id3', 'id2', 'id4']);
  assert.equal(s.decisions.id1.decision, 'keep');
  assert.equal(P.undo(s).session.order[0], 'id2', 'undo survives a reload');
  // Decisions for videos no longer in the file are dropped.
  s = P.start(more.slice(1), saved);
  assert.deepEqual(Object.keys(s.decisions), []);
});

test('exports decisions and kept.txt in the batch order', async () => {
  const { items } = await P.parse([1, 2, 3].map((n) => line(n)).join('\n'));
  let s = P.start(items);
  s = P.later(s);
  s = P.decide(s, 'reject', '2026-12-29T10:00:00Z');
  s = P.decide(s, 'keep', '2026-12-29T10:00:01Z');
  s = P.decide(s, 'keep', '2026-12-29T10:00:02Z');
  assert.equal(P.exportKept(s, items), 'https://b.example/v1.mp4\nhttps://b.example/v3.mp4\n');
  const lines = P.exportDecisions(s, items).trim().split('\n').map((l) => JSON.parse(l));
  assert.deepEqual(lines[1], {
    id: 'id2', video_url: 'https://b.example/v2.mp4', decision: 'reject', at: '2026-12-29T10:00:00Z',
  });
  assert.equal(lines.length, 3);
});

test('helpers', async () => {
  const { items } = await P.parse(line(1));
  assert.equal(P.storageKey('a.jsonl', items), 'pressreel:a.jsonl:1:id1');
  assert.equal(P.safeLink('javascript:alert(1)'), null);
  assert.equal(P.safeLink('https://b.example/p/'), 'https://b.example/p/');
});
