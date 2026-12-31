import test from 'node:test';
import assert from 'node:assert/strict';
import { summarize, filterTasks, canControl, sourceLink, readPrefs, runBatch, diagnosis, selectionToOnlyFiles } from './tasks.ts';
import { sortTasks, mergeTask, mergeProgressBatch, applyProgressEvents, smoothSpeed, updateSpeedState, createSpeedState, speedFromWindow, etaFromSpeed, completionTime } from './format.ts';

const tasks = ['downloading','checking','queued','paused','failed','completed'].map((status, i) => ({
  id: String(i), status, fileName: `File ${i}`, destination: 'D:/目录', url: `https://host/${i}`, speed: 128, bt: null,
}));

test('only downloading contributes speed and active count; search intersects the category', () => {
  assert.deepEqual(filterTasks(tasks, 'all', '', false), []);
  const stats = summarize(tasks);
  assert.equal(stats.speed, 128);
  assert.equal(stats.downloading, 1);
  for (const task of tasks) assert.deepEqual(filterTasks(tasks, task.status, ' FILE '), [task]);
  assert.deepEqual(filterTasks(tasks, 'failed', 'file 3'), []);
  assert.deepEqual(filterTasks(tasks, 'all', 'host/5'), [tasks[5]]);
  assert.equal(filterTasks(tasks, 'all', '目录').length, 6);
});

test('batch targets visible eligible tasks, continues after an error and reports it', async () => {
  assert.deepEqual(tasks.filter(t => canControl(t, 'pause')).map(t => t.id), ['0','2']);
  const seen = [];
  const result = await runBatch(tasks, 'resume', async id => { seen.push(id); if (id === '3') throw Error('offline'); });
  assert.deepEqual(seen, ['3','4']);
  assert.deepEqual(result, { succeeded: 1, failed: 1 });
});

test('local torrent paths and restored bt ids are never copied as links', () => {
  const bt = { infoHash: 'a'.repeat(40), idleSeconds: 60 };
  for (const url of ['D:/tmp/private.torrent', 'bt:abc']) assert.equal(sourceLink({bt,url}), `magnet:?xt=urn:btih:${bt.infoHash}`);
  assert.equal(sourceLink(tasks[1]), 'https://host/1');
  assert.equal(sourceLink({bt,url:'magnet:?xt=abc&tr=1'}), 'magnet:?xt=abc&tr=1');
  assert.match(diagnosis({...tasks[0],bt,peersConnected:0}), /节点/);
  assert.equal(diagnosis({...tasks[3],bt,peersConnected:0}), '');
});

test('preferences survive restart; invalid stored values safely fall back', () => {
  const valid = {destination:'D:/docs', connections:12, max:3, kib:256};
  assert.deepEqual(readPrefs(JSON.stringify(valid)), valid);
  const defaults = {destination:'', connections:32, max:0, kib:0};
  assert.deepEqual(readPrefs('{'), defaults);
  assert.deepEqual(readPrefs('{"destination":4,"connections":33,"max":-2,"kib":10}'), defaults);
});

test('torrent file selection: all ticked sends null, partial sends indices, none is rejected', () => {
  const files = [{path:'a.mkv', length:1}, {path:'b.srt', length:1}, {path:'c.nfo', length:1}];
  // Everything ticked (or a single-file torrent) -> no restriction at all.
  assert.equal(selectionToOnlyFiles(files, new Set([0,1,2])), null);
  assert.equal(selectionToOnlyFiles(files.slice(0,1), new Set([0])), null);
  // Partial selection -> the ticked indices, in file order.
  assert.deepEqual(selectionToOnlyFiles(files, new Set([2,0])), [0,2]);
  // Nothing ticked -> caller must block the submit.
  assert.equal(selectionToOnlyFiles(files, new Set()), undefined);
  // Stale indices from a re-parsed torrent are ignored rather than sent.
  assert.deepEqual(selectionToOnlyFiles(files, new Set([1,7])), [1]);
});

const mkTask = (id, extra = {}) => ({
  id, status: 'downloading', fileName: `File ${id}`, destination: 'D:/dl',
  url: `https://host/${id}`, downloaded: 0, total: 100000, speed: 0,
  etaSeconds: null, peersConnected: 0, peersSeen: 0, bt: null, ...extra,
});

test('mergeTask respects tombstones so late progress cannot resurrect a deleted task', () => {
  const kept = mkTask('a', { created_at: 100 });
  const deleted = mkTask('b', { created_at: 200 });
  const tombstones = new Set(['b']);
  const late = mkTask('b', { downloaded: 999, status: 'completed' });
  const merged = mergeTask([kept, deleted], late, tombstones);
  assert.deepEqual(merged, [kept, deleted]);
  assert.equal(mergeProgressBatch([kept, deleted], [late, mkTask('a', { downloaded: 50 })], tombstones)[0].downloaded, 50);
  // Existing rows keep their object identity; only the updated row is replaced.
  const batch = mergeProgressBatch([kept, deleted], [mkTask('a', { downloaded: 10 })], tombstones);
  assert.equal(batch[1], deleted);
  assert.notEqual(batch[0], kept);
});

test('mergeTask deduplicates restored BT tasks by infoHash and sortTasks uses created_at', () => {
  const bt = { infoHash: 'a'.repeat(40), idleSeconds: 0 };
  const infoHashDup = mkTask('new', { bt, created_at: 300 });
  const merged = mergeTask([mkTask('old', { bt, created_at: 100 })], infoHashDup);
  assert.deepEqual(merged.map(t => t.id), ['new']);
  const sorted = sortTasks([
    mkTask('c', { created_at: 300 }), mkTask('a'), mkTask('b', { created_at: 200 }),
  ]);
  assert.deepEqual(sorted.map(t => t.id), ['a', 'b', 'c']);
});

test('EWMA smooths speed spikes and ETA uses a multi-second window', () => {
  assert.equal(smoothSpeed(null, 1000), 1000);
  assert.equal(smoothSpeed(0, 1000, 0.3), 300);
  assert.equal(smoothSpeed(300, 1000, 0.3), 510);
  assert.equal(smoothSpeed(510, 10000, 0.3), 3357);

  let state = createSpeedState(0, 0);
  state = updateSpeedState(state, 1000, 1000, 0, { remaining: 99000 });
  state = updateSpeedState(state, 2000, 2000, 0, { remaining: 98000 });
  state = updateSpeedState(state, 12000, 3000, 0, { remaining: 88000 });
  assert.equal(state.ewma, 3357);
  assert.ok(speedFromWindow(state, 3000) > 1000);
  assert.ok(etaFromSpeed(88000, 2000) === 44);

  // Fixed completion timestamp does not drift on small ETA changes.
  let stable = createSpeedState(0, 0);
  for (let i = 0; i < 8; i++) {
    stable = updateSpeedState(stable, i * 1000, i * 1000, 1000, { remaining: 100000 - i * 1000 });
  }
  const firstAt = stable.completionAt;
  for (let i = 8; i <= 16; i++) {
    stable = updateSpeedState(stable, i * 1000, i * 1000, 1000, { remaining: 100000 - i * 1000 });
    assert.equal(stable.completionAt, firstAt);
  }
  assert.equal(typeof completionTime(firstAt), 'string');
});

test('applyProgressEvents filters tombstones, smooths speed and anchors completionAt', () => {
  const a = mkTask('a', { created_at: 1 });
  const b = mkTask('b', { created_at: 2 });
  let current = [a, b];
  let states = new Map();
  const tombstones = new Set(['b']);
  const steps = [[0, 0], [1000, 1000], [2000, 2000], [3000, 3000]];
  for (const [downloaded, at] of steps) {
    const result = applyProgressEvents(current, [
      mkTask('b', { downloaded: 50000 }),
      mkTask('a', { downloaded }),
    ], tombstones, states, at);
    current = result.tasks;
    states = result.speedStates;
  }
  assert.equal(current[1], b); // untouched row keeps identity
  assert.equal(current[0].speed, 657);
  assert.equal(current[0].completionAt, states.get('a').completionAt);
  assert.equal(current[0].etaSeconds, (current[0].completionAt - 3000) / 1000);
});
