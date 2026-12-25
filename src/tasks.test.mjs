import test from 'node:test';
import assert from 'node:assert/strict';
import { summarize, filterTasks, canControl, sourceLink, readPrefs, runBatch, diagnosis, selectionToOnlyFiles } from './tasks.ts';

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
