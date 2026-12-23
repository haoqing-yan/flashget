// node --experimental-strip-types --test src/batch.test.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import { setImmediate as nextTurn } from 'node:timers/promises';
import { splitLinks, createIntake } from './batch.ts';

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
