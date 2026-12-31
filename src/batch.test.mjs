// node --experimental-strip-types --test src/batch.test.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import { setImmediate as nextTurn } from 'node:timers/promises';
import { splitLinks, createIntake, parseDropInput, normalizeFilePath } from './batch.ts';

const first = 'magnet:?xt=urn:btih:1111111111111111111111111111111111111111';
const second = 'magnet:?xt=urn:btih:2222222222222222222222222222222222222222';
const http = 'https://example.org/a?x=1&y=2';

test('preserve URLs, original line numbers and order across blank and duplicate lines', () => {
  assert.deepEqual(splitLinks(` ${first}\r\n\n${http}\n${first}\r${second} `), [
    { source: first, line: 1, kind: 'magnet' },
    { source: http, line: 3, kind: 'http' },
    { source: second, line: 5, kind: 'magnet' },
  ]);
});

test('a stalled magnet and an invalid link cannot hold up another magnet or HTTP', async () => {
  const gate = Promise.withResolvers();
  const enqueue = createIntake();
  const finished = [];
  const jobs = splitLinks(`${first}\nbad\n${second}\n${http}`).map(item =>
    enqueue(item.kind, async () => {
      if (item.source === first) await gate.promise;
      if (item.source === 'bad') throw new Error('invalid');
      finished.push(item.source);
    }));
  const done = Promise.allSettled(jobs);
  await nextTurn();
  assert.deepEqual(finished.sort(), [http, second]);
  gate.resolve();
  assert.deepEqual((await done).map(r => r.status), ['fulfilled', 'rejected', 'fulfilled', 'fulfilled']);
});

for (const kind of ['torrent', 'http']) {
  test(`${kind} submissions share capacity across batches, even after failure`, async () => {
    const enqueue = createIntake();
    const gate = Promise.withResolvers();
    const starts = [];
    const submit = i => enqueue(kind, async () => {
      starts.push(i);
      await gate.promise;
      if (i === 0) throw new Error('invalid');
    });
    const batch = [0, 1, 2, 3].map(submit);
    const later = submit(4);
    const done = Promise.allSettled([...batch, later]);
    await nextTurn();
    assert.deepEqual(starts, [0, 1, 2, 3]);
    gate.resolve();
    assert.equal((await done)[4].status, 'fulfilled');
    assert.deepEqual(starts, [0, 1, 2, 3, 4]);
  });
}

test('dragged .torrent files, file:// URIs and links are parsed into intake items', () => {
  assert.equal(normalizeFilePath('file:///C:/Users/me/a%20b.torrent'), 'C:/Users/me/a b.torrent');
  assert.equal(normalizeFilePath('D:\\dl\\c.torrent'), 'D:/dl/c.torrent');

  const items = parseDropInput(
    `${first}\nfile:///C:/Users/me/a%20b.torrent\n${http}\nD:\\dl\\c.torrent\nnot-a-link`,
    ['D:\\dl\\c.torrent', 'D:\\dl\\ignored.txt', 'file:///C:/Users/me/a%20b.torrent'],
  );
  assert.deepEqual(items, [
    { source: 'D:/dl/c.torrent', line: 1, kind: 'torrent' },
    { source: 'C:/Users/me/a b.torrent', line: 2, kind: 'torrent' },
    { source: first, line: 3, kind: 'magnet' },
    { source: http, line: 4, kind: 'http' },
  ]);
  assert.deepEqual(parseDropInput('', []), []);
});
