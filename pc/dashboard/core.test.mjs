// Tests for the console's pure logic: the <script id="mewo-core"> block in index.html.
// Run: node --test pc/dashboard/core.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const html = readFileSync(new URL('./index.html', import.meta.url), 'utf8');
const block = html.match(/<script id="mewo-core">([\s\S]*?)<\/script>/);
assert.ok(block, 'index.html has a <script id="mewo-core"> block');
// Same realm on purpose: a vm context would make deepStrictEqual fail on its objects.
const root = {};
new Function('window', block[1])(root);
const C = root.MewoCore;

const NOW = new Date(2026, 9, 14, 15, 0, 0).getTime();
const MIN = 60e3, H = 3600e3, DAY = 24 * H;
const S = (id, o = {}) => ({ id, state: 'idle', project: 'mobile', pc_id: 'me', last_ts: NOW - H, title: id, ...o });
const E = (id, o = {}) => ({ id, ts: NOW - H, kind: 'stop', project: 'mobile', pc_id: 'me', session_id: 'a', message: 'done', ...o });
const F = (o = {}) => ({ ...C.defaultFilters(), ...o });
const ids = (list) => list.map((x) => x.id);
const passing = (list, f, ignore = false) => ids(list.filter((s) => C.sessionPasses(s, f, NOW, ignore)));

// ---------- prefs ----------

test('constants', () => {
  assert.deepEqual(C.STATES, ['working', 'waiting', 'failed', 'stopped', 'idle', 'ended']);
  assert.equal(C.ALPHA_MIN, 0.001);
});

test('defaultFilters and defaultPrefs are fresh objects every call', () => {
  assert.deepEqual(C.defaultFilters(), { status: [], projects: [], pcs: [], range: 'all', q: '' });
  assert.deepEqual(C.defaultPrefs(), { v: 1, hidden: {}, feed_cleared_at: 0, filters: { status: [], projects: [], pcs: [], range: 'all' } });
  const a = C.defaultPrefs(); a.hidden.x = 1; a.filters.status.push('idle');
  assert.deepEqual(C.defaultPrefs().hidden, {});
  assert.deepEqual(C.defaultPrefs().filters.status, []);
  const f = C.defaultFilters(); f.pcs.push('me');
  assert.deepEqual(C.defaultFilters().pcs, []);
});

test('normPrefs: missing or non-object input gives the defaults', () => {
  for (const p of [undefined, null, 'x', 42, [1, 2], {}]) assert.deepEqual(C.normPrefs(p), C.defaultPrefs(), JSON.stringify(p));
});

test('normPrefs keeps a valid document as it is', () => {
  const p = { v: 1, hidden: { a: NOW - H, b: 0 }, feed_cleared_at: NOW - DAY, filters: { status: ['idle', 'ended'], projects: ['mobile'], pcs: ['me', 'peer'], range: '7d' } };
  assert.deepEqual(C.normPrefs(structuredClone(p)), p);
});

test('normPrefs drops bad fields one by one', () => {
  const p = C.normPrefs({
    v: 7, extra: true,
    hidden: { a: NOW, b: 'yesterday', c: null, d: NaN },
    feed_cleared_at: 'soon',
    filters: { status: ['idle', 'sleeping', 3], projects: 'mobile', pcs: ['me', 5], range: 'forever', q: 'not saved' },
  });
  assert.deepEqual(p, { v: 1, hidden: { a: NOW }, feed_cleared_at: 0, filters: { status: ['idle'], projects: [], pcs: ['me'], range: 'all' } });
  assert.deepEqual(C.normPrefs({ hidden: [1], filters: 'x', feed_cleared_at: -5 }), C.defaultPrefs());
});

test('normPrefs output does not share arrays with its input', () => {
  const input = { filters: { status: ['idle'], projects: ['mobile'], pcs: [], range: '1h' } };
  const p = C.normPrefs(input);
  p.filters.status.push('ended');
  assert.deepEqual(input.filters.status, ['idle']);
});

// ---------- filters ----------

test('rangeStart for every range', () => {
  assert.equal(C.rangeStart('1h', NOW), NOW - H);
  assert.equal(C.rangeStart('today', NOW), new Date(2026, 9, 14).getTime());
  assert.equal(C.rangeStart('today', NOW), NOW - 15 * H); // local midnight, 15:00 is NOW
  assert.equal(C.rangeStart('7d', NOW), NOW - 7 * DAY);
  assert.equal(C.rangeStart('all', NOW), 0);
  assert.equal(C.rangeStart('bogus', NOW), 0);
});

test('projectOf falls back to unknown', () => {
  assert.equal(C.projectOf({ project: 'pc' }), 'pc');
  assert.equal(C.projectOf({}), 'unknown');
  assert.equal(C.projectOf({ project: '' }), 'unknown');
});

test('matchesQuery: each field, any case, plain text', () => {
  const s = S('a', { title: 'Fix Login', project: 'Mobile', branch: 'feature/chat', last_text: 'Ran the tests', cwd: '/Users/x/repo-one' });
  for (const q of ['login', 'MOBILE', 'feature/ch', 'the tests', 'repo-one', '  fix  ']) assert.equal(C.matchesQuery(s, q), true, q);
  assert.equal(C.matchesQuery(s, 'nothing like it'), false);
  for (const q of ['', '   ', undefined, null]) assert.equal(C.matchesQuery(s, q), true, String(q));
  assert.equal(C.matchesQuery({ id: 'bare' }, 'x'), false); // missing fields do not throw
});

test('matchesQuery treats regex characters literally', () => {
  assert.equal(C.matchesQuery(S('a', { last_text: 'then call a.b(1)' }), 'a.b('), true);
  assert.equal(C.matchesQuery(S('b', { last_text: 'then call axb(1)' }), 'a.b('), false);
  assert.equal(C.matchesQuery(S('c', { title: 'price $5 [x]' }), '$5 [x'), true);
});

const MIX = [
  S('w', { state: 'working', project: 'mobile', pc_id: 'me' }),
  S('q', { state: 'waiting', project: 'pc', pc_id: 'me' }),
  S('i', { state: 'idle', project: 'web', pc_id: 'peer' }),
  S('e', { state: 'ended', project: 'mobile', pc_id: 'peer' }),
  S('n', { state: 'idle', project: undefined, pc_id: 'me' }),
];

test('sessionPasses: status filter', () => {
  assert.deepEqual(passing(MIX, F()), ['w', 'q', 'i', 'e', 'n']);
  assert.deepEqual(passing(MIX, F({ status: ['working'] })), ['w']);
  assert.deepEqual(passing(MIX, F({ status: ['idle', 'ended'] })), ['i', 'e', 'n']);
});

test('sessionPasses: projects filter, unknown project', () => {
  assert.deepEqual(passing(MIX, F({ projects: ['mobile'] })), ['w', 'e']);
  assert.deepEqual(passing(MIX, F({ projects: ['pc', 'web'] })), ['q', 'i']);
  assert.deepEqual(passing(MIX, F({ projects: ['unknown'] })), ['n']); // a session with no project sits under "unknown"
  assert.deepEqual(passing(MIX, F({ projects: ['no-such-project'] })), []);
});

test('sessionPasses: computers filter', () => {
  assert.deepEqual(passing(MIX, F({ pcs: ['peer'] })), ['i', 'e']);
  assert.deepEqual(passing(MIX, F({ pcs: ['me', 'peer'] })), ['w', 'q', 'i', 'e', 'n']);
  assert.deepEqual(passing(MIX, F({ pcs: ['gone'] })), []);
});

test('sessionPasses: dimensions combine with AND, values within one with OR', () => {
  assert.deepEqual(passing(MIX, F({ status: ['idle', 'ended'], pcs: ['peer'], projects: ['mobile'] })), ['e']);
  assert.deepEqual(passing(MIX, F({ status: ['working'], pcs: ['peer'] })), []);
});

test('sessionPasses: time range by last_ts', () => {
  const list = [
    S('m30', { last_ts: NOW - 30 * MIN }),
    S('h2', { last_ts: NOW - 2 * H }),
    S('today1am', { last_ts: NOW - 14 * H }),
    S('yday11pm', { last_ts: NOW - 16 * H }),
    S('d3', { last_ts: NOW - 3 * DAY }),
    S('d10', { last_ts: NOW - 10 * DAY }),
    S('never', { last_ts: undefined }),
  ];
  assert.deepEqual(passing(list, F({ range: '1h' })), ['m30']);
  assert.deepEqual(passing(list, F({ range: 'today' })), ['m30', 'h2', 'today1am']);
  assert.deepEqual(passing(list, F({ range: '7d' })), ['m30', 'h2', 'today1am', 'yday11pm', 'd3']);
  assert.deepEqual(passing(list, F({ range: 'all' })), ids(list));
});

test('sessionPasses: search', () => {
  const list = [S('a', { title: 'Chat screen' }), S('b', { last_text: 'chat is done' }), S('c', { title: 'Relay' })];
  assert.deepEqual(passing(list, F({ q: 'CHAT' })), ['a', 'b']);
});

test('sessionPasses with ignoreFacets keeps range and search only', () => {
  const f = F({ status: ['working'], projects: ['pc'], pcs: ['peer'], range: '1h', q: 'x' });
  const list = [S('hit-x', { state: 'ended', last_ts: NOW - 5 * MIN }), S('old-x', { last_ts: NOW - 2 * H }), S('new-y', { last_ts: NOW - 5 * MIN, title: 'y' })];
  assert.deepEqual(passing(list, f), []);
  assert.deepEqual(passing(list, f, true), ['hit-x']);
});

// ---------- hiding ----------

test('isHidden: hidden while last_ts <= the stored value, woken after', () => {
  const hidden = { a: NOW - H };
  assert.equal(C.isHidden(S('a'), hidden), true); // equal
  assert.equal(C.isHidden(S('a', { last_ts: NOW - 2 * H }), hidden), true); // older
  assert.equal(C.isHidden(S('a', { last_ts: NOW - H + 1 }), hidden), false); // woke up
  assert.equal(C.isHidden(S('b'), hidden), false);
  assert.equal(C.isHidden(S('z', { last_ts: undefined }), { z: 0 }), true);
  assert.equal(C.isHidden(S('toString'), {}), false); // own keys only
  assert.equal(C.isHidden(S('a'), undefined), false);
});

test('hideIds stores each session last_ts and returns a new map', () => {
  const before = { old: 5 };
  const list = [S('a', { last_ts: NOW - H }), S('b', { last_ts: NOW - 2 * H }), S('c')];
  const after = C.hideIds(before, list, ['a', 'b', 'missing']);
  assert.deepEqual(after, { old: 5, a: NOW - H, b: NOW - 2 * H });
  assert.deepEqual(before, { old: 5 }, 'the old map stays as it was, so Undo can put it back');
  assert.equal(C.isHidden(list[0], after), true);
  assert.equal(C.isHidden(list[2], after), false);
});

test('unhideIds removes ids and returns a new map', () => {
  const before = { a: 1, b: 2, c: 3 };
  assert.deepEqual(C.unhideIds(before, ['a', 'c', 'nope']), { b: 2 });
  assert.deepEqual(before, { a: 1, b: 2, c: 3 });
});

test('pruneHidden drops woken sessions and long-gone ones', () => {
  const hidden = {
    still: NOW - H, // present, still hidden: kept
    woke: NOW - 2 * H, // present, newer activity: dropped
    gone: NOW - 10 * DAY, // missing for now (peer offline?), recent: kept
    ancient: NOW - 31 * DAY, // missing and older than 30 days: dropped
  };
  const sessions = [S('still', { last_ts: NOW - H }), S('woke', { last_ts: NOW - H })];
  assert.deepEqual(C.pruneHidden(hidden, sessions, NOW), { still: NOW - H, gone: NOW - 10 * DAY });
  assert.equal(Object.keys(hidden).length, 4, 'input untouched');
});

test('eventPasses: cleared feed, range, hidden session', () => {
  const f = F();
  assert.equal(C.eventPasses(E('1'), f, NOW, new Set(), 0), true);
  assert.equal(C.eventPasses(E('1'), f, NOW, null, 0), true);
  assert.equal(C.eventPasses(E('1', { ts: NOW - H }), f, NOW, new Set(), NOW - H), false, 'at the clear time');
  assert.equal(C.eventPasses(E('1', { ts: NOW - H + 1 }), f, NOW, new Set(), NOW - H), true, 'after it');
  assert.equal(C.eventPasses(E('1', { ts: NOW - 2 * H }), F({ range: '1h' }), NOW, new Set(), 0), false);
  assert.equal(C.eventPasses(E('1', { ts: NOW - 2 * H }), F({ range: 'today' }), NOW, new Set(), 0), true);
  assert.equal(C.eventPasses(E('1', { session_id: 'a' }), f, NOW, new Set(['a']), 0), false);
  assert.equal(C.eventPasses(E('1', { session_id: undefined }), f, NOW, new Set(['a']), 0), true);
});

test('panelWidth: limits, and sticking to the original width', () => {
  const { home, min, max } = C.PANEL_W.side;
  assert.equal(C.panelWidth('side', 5, C.STICK), min);
  assert.equal(C.panelWidth('side', 5000, C.STICK), max);
  assert.equal(C.panelWidth('side', home + C.STICK, C.STICK), home);
  assert.equal(C.panelWidth('side', home + C.STICK + 1, C.STICK), home + C.STICK + 1);
  assert.equal(C.panelWidth('side', home + 5, 0), home + 5);
});

test('normPrefs keeps the widths that differ from the original ones', () => {
  assert.deepEqual(C.normPrefs({ widths: { side: 280, inspector: 9999, other: 5 } }).widths, { side: 280, inspector: C.PANEL_W.inspector.max });
  assert.equal(C.normPrefs({ widths: { side: C.PANEL_W.side.home, inspector: 'wide' } }).widths, undefined);
});

test('eventPasses: project, computer and search; status does not apply', () => {
  assert.equal(C.eventPasses(E('1'), F({ projects: ['mobile'] }), NOW, null, 0), true);
  assert.equal(C.eventPasses(E('1'), F({ projects: ['pc'] }), NOW, null, 0), false);
  assert.equal(C.eventPasses(E('1', { project: undefined }), F({ projects: ['unknown'] }), NOW, null, 0), true);
  assert.equal(C.eventPasses(E('1'), F({ pcs: ['peer'] }), NOW, null, 0), false);
  assert.equal(C.eventPasses(E('1', { pc_id: 'peer' }), F({ pcs: ['peer'] }), NOW, null, 0), true);
  assert.equal(C.eventPasses(E('1'), F({ status: ['working'] }), NOW, null, 0), true);
  assert.equal(C.eventPasses(E('1', { message: 'Build a.b( passed' }), F({ q: 'A.B(' }), NOW, null, 0), true);
  assert.equal(C.eventPasses(E('1', { message: '', detail: 'Tests green' }), F({ q: 'green' }), NOW, null, 0), true);
  assert.equal(C.eventPasses(E('1'), F({ q: 'MOB' }), NOW, null, 0), true);
  assert.equal(C.eventPasses(E('1'), F({ q: 'nowhere' }), NOW, null, 0), false);
});

test('facetCounts ignore the facets themselves, skip hidden, keep range and search', () => {
  const list = [
    S('a', { state: 'working', project: 'mobile', pc_id: 'me' }),
    S('b', { state: 'idle', project: 'mobile', pc_id: 'peer' }),
    S('c', { state: 'idle', project: 'web', pc_id: 'me' }),
    S('hid', { state: 'ended', project: 'web', pc_id: 'me' }),
    S('old', { state: 'idle', project: 'pc', pc_id: 'me', last_ts: NOW - 3 * DAY }),
  ];
  const hidden = { hid: NOW - H };
  const f = F({ status: ['working'], projects: ['mobile'], pcs: ['me'], range: '7d' });
  assert.deepEqual(C.facetCounts(list, f, NOW, hidden), {
    status: { working: 1, idle: 3 },
    projects: { mobile: 2, web: 1, pc: 1 },
    pcs: { me: 3, peer: 1 },
  });
  assert.deepEqual(C.facetCounts(list, F({ range: 'today' }), NOW, hidden), {
    status: { working: 1, idle: 2 },
    projects: { mobile: 2, web: 1 },
    pcs: { me: 2, peer: 1 },
  });
  assert.deepEqual(C.facetCounts(list, F({ q: 'nothing matches' }), NOW, hidden), { status: {}, projects: {}, pcs: {} });
  assert.deepEqual(C.facetCounts(list, F({ q: 'old' }), NOW, {}).pcs, { me: 1 });
});

test('canRetry: Try again only where it can wake the session (v4.8)', () => {
  const s = { state: 'idle', outcome: 'failed', listening: true };
  assert.equal(C.canRetry(s), true);
  assert.match(C.outcomeNote(s), /Try again/);
  // Mewo sees to it, nothing listens, on a paired PC, ended, at work, you stopped it, in order.
  for (const x of [{ retrying: true }, { listening: false }, { peer: true }, { state: 'ended' }, { state: 'working' }, { outcome: 'stopped' }, { outcome: undefined }]) {
    assert.equal(C.canRetry({ ...s, ...x }), false, JSON.stringify(x));
    assert.doesNotMatch(C.outcomeNote({ ...s, ...x }), /Try again/, JSON.stringify(x));
  }
});

test('statusOf and outcomeNote: how a session came to rest (v4.4)', () => {
  const of = (state, outcome) => C.statusOf({ state, outcome });
  assert.deepEqual([of('idle', 'failed'), of('ended', 'failed'), of('idle', 'stopped'), of('ended', 'stopped')], ['failed', 'failed', 'stopped', 'stopped']);
  // Closed says it for these; an older daemon sends no outcome.
  assert.deepEqual([of('ended', 'gone'), of('ended', 'restart'), of('ended'), of('idle')], ['ended', 'ended', 'ended', 'idle']);
  assert.deepEqual([of('working', 'failed'), of('waiting', 'stopped')], ['working', 'waiting']);
  assert.match(C.outcomeNote({ state: 'idle', outcome: 'failed' }), /still open/);
  // v4.6: Mewo sees to it.
  for (const state of ['idle', 'ended']) assert.match(C.outcomeNote({ state, outcome: 'failed', retrying: true }), /nothing to do/);
  assert.match(C.outcomeNote({ state: 'ended', outcome: 'stopped' }), /You stopped it, and the session has ended/);
  assert.match(C.outcomeNote({ state: 'ended', outcome: 'gone' }), /unexpectedly/);
  assert.equal(C.outcomeNote({ state: 'ended' }) + C.outcomeNote({ state: 'working', outcome: 'failed' }), '');
  // Filters, counts and the clean-up go by what a session shows as.
  const list = [S('ok'), S('bad', { outcome: 'failed' }), S('esc', { outcome: 'stopped' }), S('quit', { state: 'ended', outcome: 'stopped' }), S('shut', { state: 'ended' })];
  assert.deepEqual(passing(list, F({ status: ['failed'] })), ['bad']);
  assert.deepEqual(passing(list, F({ status: ['stopped'] })), ['esc', 'quit']);
  assert.deepEqual(C.facetCounts(list, F(), NOW, {}).status, { idle: 1, failed: 1, stopped: 2, ended: 1 });
  assert.deepEqual(ids(C.cleanupTargets('finished', list, NOW)), ['ok', 'esc']);
  assert.deepEqual(ids(C.cleanupTargets('closed', list, NOW)), ['quit', 'shut']);
});

test('cleanupTargets', () => {
  const list = [
    S('w', { state: 'working', last_ts: NOW - 3 * DAY }),
    S('q', { state: 'waiting', last_ts: NOW - 3 * DAY }),
    S('i', { state: 'idle' }),
    S('e', { state: 'ended' }),
    S('i-old', { state: 'idle', last_ts: NOW - DAY - 1 }),
    S('e-old', { state: 'ended', last_ts: NOW - 2 * DAY }),
  ];
  assert.deepEqual(ids(C.cleanupTargets('finished', list, NOW)), ['i', 'i-old']);
  assert.deepEqual(ids(C.cleanupTargets('closed', list, NOW)), ['e', 'e-old']);
  assert.deepEqual(ids(C.cleanupTargets('stale', list, NOW)), ['i-old', 'e-old']);
  assert.deepEqual(C.cleanupTargets('everything', list, NOW), []);
});

// ---------- answering a request (v4.2) ----------

const PERM = { id: 'aa11', kind: 'permission', tool: 'Bash', title: 'Run a command', summary: 'npm test', detail: 'npm test', can_allow_always: true, questions: [] };
const PLAN = { id: 'bb22', kind: 'plan', tool: 'ExitPlanMode', title: 'Approve the plan', detail: '1. Do it', questions: [] };
const Q1 = { question: 'Which database?', header: 'Database', options: [{ label: 'Postgres', description: 'The usual one' }, { label: 'SQLite' }, { label: 'MySQL' }], multiSelect: false };
const Q2 = { question: 'Which checks?', header: 'Checks', options: [{ label: 'Lint' }, { label: 'Types' }, { label: 'Tests' }], multiSelect: true };
const ASK = (...questions) => ({ id: 'cc33', kind: 'question', title: 'Claude has a question', questions });
const D = (o = {}) => ({ picks: {}, other: {}, msg: '', sending: false, error: '', ...o });

test('answerFor: the three permission answers', () => {
  assert.deepEqual(C.answerFor(PERM, D(), 'allow'), { action: 'allow' });
  assert.deepEqual(C.answerFor(PERM, D(), 'allow_always'), { action: 'allow_always' });
  assert.deepEqual(C.answerFor(PERM, D(), 'deny'), { action: 'deny' });
  assert.deepEqual(C.answerFor(PERM, D({ msg: 'not this one' }), 'allow'), { action: 'allow' }, 'the reason belongs to Deny only');
  assert.equal(C.answerFor({ ...PERM, can_allow_always: false }, D(), 'allow_always'), null, 'only when the request offers it');
  for (const a of ['approve', 'reject', 'send', '', undefined]) assert.equal(C.answerFor(PERM, D(), a), null, String(a));
});

test('answerFor: the two plan answers', () => {
  assert.deepEqual(C.answerFor(PLAN, D(), 'approve'), { action: 'approve' });
  assert.deepEqual(C.answerFor(PLAN, D(), 'reject'), { action: 'reject' });
  assert.deepEqual(C.answerFor(PLAN, D({ msg: 'too big' }), 'approve'), { action: 'approve' });
  for (const a of ['allow', 'allow_always', 'deny', undefined]) assert.equal(C.answerFor(PLAN, D(), a), null, String(a));
});

test('answerFor: a blank message is left out, a given one is trimmed', () => {
  for (const msg of ['', '   ', '\n\t']) {
    assert.deepEqual(C.answerFor(PERM, D({ msg }), 'deny'), { action: 'deny' }, JSON.stringify(msg));
    assert.deepEqual(C.answerFor(PLAN, D({ msg }), 'reject'), { action: 'reject' }, JSON.stringify(msg));
  }
  assert.deepEqual(C.answerFor(PERM, D({ msg: '  use the staging key  ' }), 'deny'), { action: 'deny', message: 'use the staging key' });
  assert.deepEqual(C.answerFor(PLAN, D({ msg: '\nsplit it in two ' }), 'reject'), { action: 'reject', message: 'split it in two' });
  assert.deepEqual(C.answerFor(PERM, undefined, 'deny'), { action: 'deny' }, 'no draft yet');
});

test('answerFor: a question answer has one key per question, the full question text', () => {
  const r = ASK(Q1, Q2);
  assert.deepEqual(C.answerFor(r, D({ picks: { 0: ['SQLite'], 1: ['Tests', 'Lint'] } })), { answers: { 'Which database?': 'SQLite', 'Which checks?': 'Lint, Tests' } });
  // No action belongs to a question: whatever is passed changes nothing.
  assert.deepEqual(C.answerFor(ASK(Q1), D({ picks: { 0: ['Postgres'] } }), 'allow'), { answers: { 'Which database?': 'Postgres' } });
  const odd = ASK({ question: '__proto__', options: [{ label: 'yes' }] });
  assert.deepEqual(Object.keys(C.answerFor(odd, D({ picks: { 0: ['yes'] } })).answers), ['__proto__'], 'any text is a plain key');
});

test('answerFor: null until every question has a value', () => {
  const r = ASK(Q1, Q2);
  assert.equal(C.answerFor(r, D()), null);
  assert.equal(C.answerFor(r, undefined), null);
  assert.equal(C.answerFor(r, D({ picks: { 0: ['SQLite'] } })), null);
  assert.equal(C.answerFor(r, D({ picks: { 0: ['SQLite'], 1: [] }, other: { 1: '   ' } })), null, 'blank text is no value');
  assert.equal(C.answerFor(r, D({ picks: { 0: ['Not an option'], 1: ['Lint'] } })), null, 'a pick has to be one of the options');
  assert.deepEqual(C.answerFor(r, D({ picks: { 0: ['SQLite'] }, other: { 1: 'none' } })), { answers: { 'Which database?': 'SQLite', 'Which checks?': 'none' } });
});

test('questionValue: single-select, the typed text wins over the pick', () => {
  assert.equal(C.questionValue(Q1, ['SQLite'], ''), 'SQLite');
  assert.equal(C.questionValue(Q1, ['SQLite'], '  DuckDB '), 'DuckDB');
  assert.equal(C.questionValue(Q1, [], 'DuckDB'), 'DuckDB');
  assert.equal(C.questionValue(Q1, ['SQLite'], '   '), 'SQLite', 'blank text leaves the pick');
  assert.equal(C.questionValue(Q1, undefined, undefined), '');
  assert.equal(C.questionValue(Q1, ['Oracle'], ''), '');
});

test('questionValue: multi-select, picks in option order, the typed text last', () => {
  assert.equal(C.questionValue(Q2, ['Tests', 'Lint'], ''), 'Lint, Tests');
  assert.equal(C.questionValue(Q2, ['Tests', 'Lint'], ' a dry run '), 'Lint, Tests, a dry run');
  assert.equal(C.questionValue(Q2, ['Types'], ''), 'Types');
  assert.equal(C.questionValue(Q2, [], 'only this'), 'only this');
  assert.equal(C.questionValue(Q2, [], '  '), '');
});

test('questionsOf drops a question with no text and an option with no label', () => {
  const r = ASK(
    { question: '', options: [{ label: 'a' }] },
    { question: 'Kept?', header: 7, options: [{ label: '' }, { label: '  ' }, { label: 'Yes', description: 'Go on' }, 'No', null, { description: 'no label' }], multiSelect: 'yes' },
    'not a question', null,
    { question: 'Free text?' },
  );
  assert.deepEqual(C.questionsOf(r), [
    { question: 'Kept?', header: '', options: [{ label: 'Yes', description: 'Go on' }, { label: 'No', description: '' }], multiSelect: false },
    { question: 'Free text?', header: '', options: [], multiSelect: false },
  ]);
  // The answer follows the same list: indexes count the kept questions.
  assert.deepEqual(C.answerFor(r, D({ picks: { 0: ['No'] }, other: { 1: 'typed' } })), { answers: { 'Kept?': 'No', 'Free text?': 'typed' } });
  for (const bad of [undefined, null, {}, { questions: 'x' }, { questions: null }]) assert.deepEqual(C.questionsOf(bad), [], JSON.stringify(bad));
});

test('answeredCount counts the questions that have a value', () => {
  const r = ASK(Q1, Q2, { question: 'Anything else?' });
  assert.equal(C.answeredCount(r, D()), 0);
  assert.equal(C.answeredCount(r, undefined), 0);
  assert.equal(C.answeredCount(r, D({ picks: { 0: ['MySQL'] } })), 1);
  assert.equal(C.answeredCount(r, D({ picks: { 0: ['MySQL'], 1: ['Lint'] }, other: { 2: ' ' } })), 2);
  assert.equal(C.answeredCount(r, D({ picks: { 0: ['MySQL'], 1: ['Lint'] }, other: { 2: 'no' } })), 3);
  assert.equal(C.answeredCount(PERM, D()), 0);
});

test('reqKey: the same id on two computers is two requests', () => {
  assert.equal(C.reqKey({ id: 'aa11' }), ':aa11');
  assert.equal(C.reqKey({ id: 'aa11', pc_id: 'peer' }), 'peer:aa11');
  assert.notEqual(C.reqKey({ id: 'aa11' }), C.reqKey({ id: 'aa11', pc_id: 'peer' }));
  assert.notEqual(C.reqKey({ id: 'aa11', pc_id: 'peer' }), C.reqKey({ id: 'aa11', pc_id: 'other' }));
  assert.equal(C.reqKey({ id: 'aa11', pc_id: '' }), C.reqKey({ id: 'aa11' }));
});

test('canAnswer: not a question with nothing to answer, not an unknown kind', () => {
  assert.equal(C.canAnswer(PERM), true);
  assert.equal(C.canAnswer(PLAN), true);
  assert.equal(C.canAnswer(ASK(Q1)), true);
  assert.equal(C.canAnswer(ASK()), false);
  assert.equal(C.canAnswer(ASK({ question: '' }, 'x')), false);
  assert.equal(C.canAnswer({ id: 'x', kind: 'question' }), false);
  assert.equal(C.canAnswer({ id: 'x', kind: 'something-new' }), false);
  assert.equal(C.canAnswer(null), false);
  assert.equal(C.answerFor(ASK(), D()), null);
  assert.equal(C.answerFor({ id: 'x', kind: 'something-new' }, D(), 'allow'), null);
});

test('planCut: a plan the daemon cut at 4000 characters', () => {
  // The daemon keeps 3999 characters and ends with "…" (ask.rs truncate_chars).
  const cut = (n, o = {}) => ({ ...PLAN, detail: 'x'.repeat(n) + '…', ...o });
  assert.equal(C.planCut(cut(3999)), true);
  assert.equal(C.planCut(cut(3998)), true, '3999 characters with the ellipsis');
  assert.equal(C.planCut(cut(3997)), false, 'a shorter plan that ends with an ellipsis of its own');
  assert.equal(C.planCut({ ...PLAN, detail: 'x'.repeat(4000) }), false, 'no ellipsis: all of it is there');
  assert.equal(C.planCut(PLAN), false);
  assert.equal(C.planCut(cut(3999, { kind: 'permission' })), false, 'a plan only');
  // Characters, not UTF-16 units: 2000 emoji are 2000 characters.
  assert.equal(C.planCut({ ...PLAN, detail: '😀'.repeat(2000) + '…' }), false);
  assert.equal(C.planCut({ ...PLAN, detail: '😀'.repeat(3999) + '…' }), true);
  for (const r of [null, undefined, {}, { kind: 'plan' }, { kind: 'plan', detail: 7 }]) assert.equal(C.planCut(r), false);
});

test('needsLabel: the toolbar count', () => {
  assert.equal(C.needsLabel(1), '1 needs you');
  assert.equal(C.needsLabel(2), '2 need you');
  assert.equal(C.needsLabel(12), '12 need you');
});

// ---------- graph model ----------

const PCS = [{ pc_id: 'me', name: 'Studio' }, { pc_id: 'peer', name: 'Laptop' }, { pc_id: 'idle-peer', name: 'Spare' }];
const node = (g, id) => g.nodes.find((n) => n.id === id);
const linksOf = (g, a, b) => g.links.filter((l) => l.source === a && l.target === b);

test('buildGraph: a project shared by two computers is one node, linked to each once', () => {
  const list = [S('a'), S('b'), S('c', { pc_id: 'peer' }), S('d', { pc_id: 'peer' })];
  const g = C.buildGraph(list, PCS, 'me', (k) => k);
  assert.deepEqual(g.nodes.filter((n) => n.kind === 'project').map((n) => n.id), ['p:mobile']);
  assert.equal(linksOf(g, 'p:mobile', 'pc:me').length, 1);
  assert.equal(linksOf(g, 'p:mobile', 'pc:peer').length, 1);
  assert.equal(linksOf(g, 'p:mobile', 'pc:me')[0].len, 110);
  for (const id of ['a', 'b', 'c', 'd']) assert.deepEqual(linksOf(g, 's:' + id, 'p:mobile').map((l) => l.len), [60]);
  assert.equal(g.links.length, 6);
  const pc = node(g, 'pc:peer');
  assert.equal(pc.kind, 'pc'); assert.equal(pc.label, 'Laptop'); assert.equal(pc.r, 12); assert.equal(pc.ref, PCS[1]); assert.equal(pc.faded, false);
  const s = node(g, 's:a');
  assert.equal(s.kind, 'session'); assert.equal(s.label, 'a'); assert.equal(s.r, 5); assert.equal(s.ref, list[0]);
  assert.equal(node(g, 'p:mobile').label, 'mobile');
});

test('buildGraph: this computer is always there, other computers only with sessions', () => {
  const g = C.buildGraph([S('a', { pc_id: 'peer' })], PCS, 'me', null);
  assert.ok(node(g, 'pc:me'), 'self with no sessions');
  assert.equal(node(g, 'pc:me').label, 'Studio');
  assert.ok(node(g, 'pc:peer'));
  assert.equal(node(g, 'pc:idle-peer'), undefined);
  const empty = C.buildGraph([], PCS, 'me', null);
  assert.deepEqual(empty.nodes.map((n) => n.id), ['pc:me']);
  assert.deepEqual(empty.links, []);
  // A computer missing from the list still gets a node, named from its sessions.
  const g2 = C.buildGraph([S('x', { pc_id: 'other', pc_name: 'Other Mac' })], PCS, 'me', null);
  assert.equal(node(g2, 'pc:other').label, 'Other Mac');
});

test('buildGraph: feature node and links', () => {
  const list = [S('a', { feature: 'chat' }), S('b', { feature: 'chat', pc_id: 'peer', project: 'pc' }), S('c')];
  const g = C.buildGraph(list, PCS, 'me', (k) => 'Feature ' + k);
  const f = node(g, 'f:chat');
  assert.equal(f.kind, 'feature'); assert.equal(f.label, 'Feature chat'); assert.equal(f.r, 7); assert.equal(f.ref, 'chat');
  assert.deepEqual(linksOf(g, 's:a', 'f:chat').map((l) => l.len), [70]);
  assert.deepEqual(linksOf(g, 's:b', 'f:chat').map((l) => l.len), [70]);
  assert.equal(g.links.filter((l) => l.target === 'f:chat').length, 2);
  assert.equal(C.buildGraph([S('c')], PCS, 'me', null).nodes.some((n) => n.kind === 'feature'), false);
  assert.equal(C.buildGraph([S('a', { feature: 'chat' })], PCS, 'me', null).nodes.find((n) => n.kind === 'feature').label, 'chat');
});

test('buildGraph: hidden sessions shown faded', () => {
  const g = C.buildGraph([S('a', { _hidden: true }), S('b')], PCS, 'me', null);
  assert.equal(node(g, 's:a').faded, true);
  assert.equal(node(g, 's:b').faded, false);
});

test('buildGraph: project radius grows with its sessions, capped at 14', () => {
  const many = (n, project) => Array.from({ length: n }, (_, i) => S(project + i, { project }));
  const g = C.buildGraph([...many(1, 'one'), ...many(4, 'four'), ...many(100, 'lots')], PCS, 'me', null);
  assert.ok(Math.abs(node(g, 'p:one').r - 7.2) < 1e-9);
  assert.ok(Math.abs(node(g, 'p:four').r - 8.4) < 1e-9);
  assert.equal(node(g, 'p:lots').r, 14);
  assert.equal(node(g, 'p:lots').kind, 'project');
});

// ---------- physics ----------

// Two computers, three projects, twelve sessions, one feature across both computers.
function bigGraph(extra = []) {
  const list = [
    S('m1', { state: 'working', feature: 'chat' }), S('m2', { feature: 'chat' }), S('m3', { state: 'ended' }),
    S('p1', { project: 'pc', state: 'waiting' }), S('p2', { project: 'pc' }),
    S('w1', { project: 'web' }), S('w2', { project: 'web', state: 'ended' }),
    S('m4', { pc_id: 'peer', feature: 'chat' }), S('m5', { pc_id: 'peer' }),
    S('w3', { pc_id: 'peer', project: 'web' }), S('w4', { pc_id: 'peer', project: 'web', state: 'working' }), S('w5', { pc_id: 'peer', project: 'web' }),
    ...extra,
  ];
  return C.buildGraph(list, PCS, 'me', (k) => k);
}
const snap = (sim) => JSON.stringify([...sim.pos].sort((a, b) => (a[0] < b[0] ? -1 : 1)));
const dist = (a, b) => Math.hypot(a.p.x - b.p.x, a.p.y - b.p.y);

test('sim: settles without overlaps and with links near their length', () => {
  const g = bigGraph(), sim = C.createSim();
  assert.equal(g.nodes.length, 2 + 3 + 12 + 1);
  sim.setGraph(g.nodes, g.links);
  sim.settle(1000);
  const byId = new Map(g.nodes.map((n) => [n.id, n]));
  for (const n of g.nodes) assert.ok(Number.isFinite(n.p.x) && Number.isFinite(n.p.y), n.id);
  for (let i = 0; i < g.nodes.length; i++) {
    for (let j = i + 1; j < g.nodes.length; j++) {
      const a = g.nodes[i], b = g.nodes[j];
      assert.ok(dist(a, b) >= a.r + b.r, `${a.id} and ${b.id} overlap: ${dist(a, b).toFixed(1)} < ${a.r + b.r}`);
    }
  }
  for (const l of g.links) {
    const d = dist(byId.get(l.source), byId.get(l.target));
    assert.ok(d < 3 * l.len, `${l.source}>${l.target} is ${d.toFixed(0)} px, len ${l.len}`);
  }
});

test('sim: settle ends within ~300 ticks, then tick() is false', () => {
  const g = bigGraph(), sim = C.createSim();
  assert.equal(sim.setGraph(g.nodes, g.links), true);
  assert.equal(sim.alpha, 1, 'the first graph starts hot');
  assert.equal(sim.tick(), true);
  const n = 1 + sim.settle(1000);
  assert.ok(n >= 290 && n <= 310, `took ${n} ticks`);
  assert.ok(sim.alpha < C.ALPHA_MIN);
  assert.equal(sim.tick(), false);
  // settle() with its default cap leaves a cold sim too.
  const sim2 = C.createSim();
  sim2.setGraph(g.nodes, g.links);
  assert.ok(sim2.settle() <= 300);
  assert.equal(sim2.tick(), false);
});

test('sim: the same graph again changes nothing', () => {
  const g = bigGraph(), sim = C.createSim();
  sim.setGraph(g.nodes, g.links); sim.settle(1000);
  const before = snap(sim), alpha = sim.alpha;
  const g2 = bigGraph(); // fresh objects, as every state update builds them
  assert.equal(sim.setGraph(g2.nodes, g2.links), false);
  assert.equal(snap(sim), before);
  assert.equal(sim.alpha, alpha, 'no reheat');
  for (const n of g2.nodes) assert.equal(n.p, sim.pos.get(n.id), 'n.p is the kept position object');
  assert.equal(sim.nodes(), g2.nodes);
  assert.equal(sim.links(), g2.links);
  // Sessions in another order are still the same graph.
  const g3 = C.buildGraph([...g2.nodes.filter((n) => n.kind === 'session').map((n) => n.ref)].reverse(), PCS, 'me', (k) => k);
  assert.equal(sim.setGraph(g3.nodes, g3.links), false);
});

test('sim: an added node leaves the others alone until the next tick', () => {
  const g = bigGraph(), sim = C.createSim();
  sim.setGraph(g.nodes, g.links); sim.settle(1000);
  const before = new Map([...sim.pos].map(([id, p]) => [id, { ...p }]));
  const g2 = bigGraph([S('new'), S('fresh', { project: 'brand-new' })]);
  assert.equal(sim.setGraph(g2.nodes, g2.links), true);
  assert.equal(sim.alpha, 0.3, 'a change reheats to 0.3, not 1');
  for (const [id, p] of before) assert.deepEqual({ ...sim.pos.get(id) }, p, id);
  const at = (id) => sim.pos.get(id);
  const gap = (a, b) => Math.hypot(at(a).x - at(b).x, at(a).y - at(b).y);
  assert.ok(Math.abs(gap('s:new', 'p:mobile') - 24) < 1e-9, 'next to its project');
  assert.ok(Math.abs(gap('p:brand-new', 'pc:me') - 24) < 1e-9, 'a new project next to its computer');
  assert.ok(Math.abs(gap('s:fresh', 'p:brand-new') - 24) < 1e-9, 'then its session next to it');
  // A removed node is a change as well, and its position is forgotten.
  const g3 = bigGraph();
  assert.equal(sim.setGraph(g3.nodes, g3.links), true);
  assert.equal(sim.pos.has('s:new'), false);
});

test('sim: a node with no placed neighbour starts near the origin', () => {
  const sim = C.createSim();
  sim.setGraph([{ id: 'pc:me', kind: 'pc', r: 12 }, { id: 'lonely', kind: 'session', r: 5 }], []);
  for (const p of sim.pos.values()) assert.ok(Math.hypot(p.x, p.y) <= 40);
});

test('sim: the layout is deterministic', () => {
  const run = () => { const g = bigGraph(), sim = C.createSim(); sim.setGraph(g.nodes, g.links); sim.settle(1000); return snap(sim); };
  assert.equal(run(), run());
});

test('sim: a pinned node holds still, unpinned it moves again', () => {
  const g = bigGraph(), sim = C.createSim();
  sim.setGraph(g.nodes, g.links); sim.settle(1000);
  sim.pin('s:m1', 300, -200);
  sim.reheat(0.3);
  assert.equal(sim.alpha, 0.3);
  sim.settle(1000);
  const p = sim.pos.get('s:m1');
  assert.deepEqual([p.x, p.y, p.vx, p.vy, p.fx, p.fy], [300, -200, 0, 0, 300, -200]);
  sim.unpin('s:m1');
  assert.equal(p.fx, null); assert.equal(p.fy, null);
  sim.reheat(0.3); sim.settle(1000);
  assert.ok(Math.hypot(p.x - 300, p.y + 200) > 50, 'pulled back toward its project');
});

test('sim: reheat never cools', () => {
  const g = bigGraph(), sim = C.createSim();
  sim.setGraph(g.nodes, g.links);
  sim.reheat(0.3);
  assert.equal(sim.alpha, 1);
});

test('sim: collision opens an overlap in one tick, even when nearly cold', () => {
  const a = { id: 'a', r: 5 }, b = { id: 'b', r: 5 }, sim = C.createSim();
  sim.setGraph([a, b], []); sim.settle(1000);
  // Pinned a, free b: b takes the whole push.
  sim.pin('a', 0, 0); sim.pin('b', 3, 0); sim.unpin('b');
  sim.reheat(0.002); sim.tick();
  assert.deepEqual([a.p.x, a.p.y], [0, 0]);
  assert.ok(dist(a, b) >= 16 - 1e-9 && dist(a, b) < 16.5, `gap ${dist(a, b)}`); // r + r + 6
  // Both free: each moves half, so the midpoint stays put.
  sim.pin('a', 0, 0); sim.pin('b', 4, 0); sim.unpin('a'); sim.unpin('b');
  sim.reheat(0.002); sim.tick();
  assert.ok(dist(a, b) >= 16 - 1e-9 && dist(a, b) < 16.5, `gap ${dist(a, b)}`);
  assert.ok(Math.abs((a.p.x + b.p.x) / 2 - 2) < 0.1 && Math.abs(a.p.y + b.p.y) < 0.1, 'midpoint kept');
});

test('sim: nodes on the same spot are pushed apart', () => {
  const ns = [{ id: 'a', r: 5 }, { id: 'b', r: 5 }, { id: 'c', r: 7 }];
  const sim = C.createSim();
  sim.setGraph(ns, []);
  for (const n of ns) sim.pin(n.id, 10, 10);
  sim.tick();
  for (const n of ns) sim.unpin(n.id);
  sim.reheat(1); sim.settle(1000);
  for (let i = 0; i < ns.length; i++) for (let j = i + 1; j < ns.length; j++) assert.ok(dist(ns[i], ns[j]) >= ns[i].r + ns[j].r, `${ns[i].id}/${ns[j].id}`);
});

// ---------- messages to send ----------

// An OutboxItem as the daemon sends it (PROTOCOL.md v4.3); `sent_at` is absent until it is sent.
const M = (id, o = {}) => ({ id, session_id: 's1', session_title: 'Sign-off', project: 'mobile', to: 'Ahmed Ali', via: 'WhatsApp', text: 'Hi Ahmed', ts: NOW - H, ...o });
const names = (list) => list.map((p) => p.name);
const keysOf = (items) => [...new Set(items.map((it) => C.personKey(it.to)))];
// The five the counting tests share: Ahmed Ali has one of two unsent, Omar two of two, Sara none of one.
const BOX = [M('a'), M('b', { sent_at: NOW }), M('c', { to: 'Sara', sent_at: NOW - H }), M('d', { to: 'Omar' }), M('e', { to: 'Omar', sent_at: 0 })];

test('personKey ignores case and extra spaces, personName keeps the spelling', () => {
  for (const n of ['Ahmed Ali', 'ahmed ali', 'AHMED ALI', '  Ahmed   Ali ', 'Ahmed\tAli', 'ahmed\n ali']) assert.equal(C.personKey(n), 'ahmed ali', JSON.stringify(n));
  assert.notEqual(C.personKey('Ahmed Ali'), C.personKey('Ahmed Aly'));
  assert.equal(C.personName('  Ahmed   Ali '), 'Ahmed Ali');
  assert.equal(C.personName('أحمد   علي'), 'أحمد علي');
  assert.equal(C.personKey(42), '42', 'anything that is not text is read as text');
});

test('an empty recipient is the person "Unknown"', () => {
  for (const to of ['', '   ', undefined, null]) {
    assert.equal(C.personName(to), 'Unknown', JSON.stringify(to));
    assert.equal(C.personKey(to), 'unknown', JSON.stringify(to));
  }
  const list = [M('a', { to: '' }), M('b', { to: undefined }), M('c', { to: 'unknown' }), M('d')];
  assert.deepEqual(C.outboxPeople(list), [{ key: 'ahmed ali', name: 'Ahmed Ali', unsent: 1, total: 1 }, { key: 'unknown', name: 'Unknown', unsent: 3, total: 3 }]);
  assert.equal(C.outboxPasses(list[0], { person: 'unknown' }), true);
  assert.equal(C.outboxPasses(list[3], { person: 'unknown' }), false);
  assert.deepEqual(ids(C.sortOutbox(list)), ['d', 'a', 'b', 'c']);
});

test('outboxPeople: one person whatever the case and the spacing of the name', () => {
  const list = [M('a', { to: 'Ahmed Ali' }), M('b', { to: 'ahmed ali' }), M('c', { to: '  AHMED   ALI ' }), M('d', { to: 'Sara' })];
  assert.deepEqual(C.outboxPeople(list), [{ key: 'ahmed ali', name: 'Ahmed Ali', unsent: 3, total: 3 }, { key: 'sara', name: 'Sara', unsent: 1, total: 1 }]);
});

test('outboxPeople: the name shown is the spelling of the newest item', () => {
  const list = [M('old', { to: 'ahmed ali', ts: NOW - 3 * H }), M('new', { to: 'Ahmed  Ali', ts: NOW - H }), M('mid', { to: 'AHMED ALI', ts: NOW - 2 * H })];
  assert.deepEqual(names(C.outboxPeople(list)), ['Ahmed Ali']);
  assert.deepEqual(names(C.outboxPeople([...list].reverse())), ['Ahmed Ali'], 'whatever the order of the list');
  // Written at the same time: the first one listed (the daemon lists the newest first).
  assert.deepEqual(names(C.outboxPeople([M('a', { to: 'SARA' }), M('b', { to: 'sara' })])), ['SARA']);
  // The newest one is sent and not shown: it still says how the person is spelled.
  assert.deepEqual(names(C.outboxPeople([M('a', { to: 'sara', ts: NOW - 2 * H }), M('b', { to: 'Sara', sent_at: NOW })])), ['Sara']);
});

test('outboxPeople: sorted by name, case and accents aside', () => {
  const list = ['bob', 'Zed', 'alice', 'Carol', 'élodie', 'Dave'].map((to, i) => M('m' + i, { to }));
  const want = ['alice', 'bob', 'Carol', 'Dave', 'élodie', 'Zed'];
  assert.deepEqual(names(C.outboxPeople(list)), want);
  assert.deepEqual(names(C.outboxPeople([...list].reverse())), want);
  // Two people whose names sort as equal: the key decides, the same way every time.
  const twins = [M('1', { to: 'José' }), M('2', { to: 'Jose' })];
  assert.deepEqual(names(C.outboxPeople(twins)), ['Jose', 'José']);
  assert.deepEqual(names(C.outboxPeople([...twins].reverse())), ['Jose', 'José']);
});

test('outboxPeople: unsent counts, and who has nothing unsent only with showSent', () => {
  const unsent = [{ key: 'ahmed ali', name: 'Ahmed Ali', unsent: 1, total: 2 }, { key: 'omar', name: 'Omar', unsent: 2, total: 2 }];
  assert.deepEqual(C.outboxPeople(BOX), unsent);
  assert.deepEqual(C.outboxPeople(BOX, {}), unsent);
  assert.deepEqual(C.outboxPeople(BOX, { showSent: false }), unsent);
  assert.deepEqual(C.outboxPeople(BOX, { showSent: true }), [...unsent, { key: 'sara', name: 'Sara', unsent: 0, total: 1 }]);
  for (const none of [undefined, null, []]) assert.deepEqual(C.outboxPeople(none, { showSent: true }), [], JSON.stringify(none));
});

test('outboxCounts: unsent and total', () => {
  assert.deepEqual(C.outboxCounts(BOX), { unsent: 3, total: 5 });
  for (const none of [undefined, null, []]) assert.deepEqual(C.outboxCounts(none), { unsent: 0, total: 0 }, JSON.stringify(none));
  // Only the keys an item must have: the optional ones are absent, which reads as not sent.
  const bare = [{ id: 'x', session_id: 's1', to: 'Sara', text: 'Hello', ts: NOW }];
  assert.deepEqual(C.outboxCounts(bare), { unsent: 1, total: 1 });
  assert.deepEqual(C.outboxPeople(bare), [{ key: 'sara', name: 'Sara', unsent: 1, total: 1 }]);
  assert.equal(C.outboxPasses(bare[0], {}), true);
  assert.deepEqual(C.sortOutbox(bare), bare);
});

test('outboxPasses: the picked person and Show sent', () => {
  const a = M('a'), sent = M('b', { sent_at: NOW }), sara = M('c', { to: ' SARA ' });
  assert.equal(C.outboxPasses(a), true);
  assert.equal(C.outboxPasses(a, {}), true);
  assert.equal(C.outboxPasses(a, { person: '' }), true, 'no person is everyone');
  assert.equal(C.outboxPasses(a, { person: 'ahmed ali' }), true);
  assert.equal(C.outboxPasses(a, { person: 'sara' }), false);
  assert.equal(C.outboxPasses(sara, { person: 'sara' }), true, 'the name is compared by its key');
  assert.equal(C.outboxPasses(sent, {}), false);
  assert.equal(C.outboxPasses(sent, { showSent: false }), false);
  assert.equal(C.outboxPasses(sent, { showSent: true }), true);
  assert.equal(C.outboxPasses(sent, { person: 'ahmed ali' }), false);
  assert.equal(C.outboxPasses(sent, { person: 'ahmed ali', showSent: true }), true);
  assert.equal(C.outboxPasses(sent, { person: 'sara', showSent: true }), false);
  assert.deepEqual(ids(BOX.filter((it) => C.outboxPasses(it, { person: 'omar' }))), ['d', 'e']);
  assert.deepEqual(ids(BOX.filter((it) => C.outboxPasses(it, { showSent: true }))), ['a', 'b', 'c', 'd', 'e']);
});

test('sortOutbox: people A to Z, the newest first inside a person, a new array', () => {
  const list = [
    M('s-old', { to: 'Sara', ts: NOW - 3 * H }), M('a-old', { to: 'ahmed ali', ts: NOW - 5 * H }), M('z', { to: 'Zed', ts: NOW }),
    M('a-new', { to: 'Ahmed Ali', ts: NOW - H }), M('s-new', { to: 'sara', ts: NOW - 2 * H }), M('a-sent', { to: 'AHMED ALI', ts: NOW - 2 * H, sent_at: NOW }),
  ];
  const want = ['a-new', 'a-sent', 'a-old', 's-new', 's-old', 'z'];
  const out = C.sortOutbox(list);
  assert.deepEqual(ids(out), want);
  assert.notEqual(out, list, 'a new array');
  assert.equal(out[0], list[3], 'holding the same items');
  assert.deepEqual(ids(C.sortOutbox([...list].reverse())), want);
  // Written at the same time: by id, so two states never swap them. No time at all goes last.
  assert.deepEqual(ids(C.sortOutbox([M('b'), M('c'), M('a')])), ['a', 'b', 'c']);
  assert.deepEqual(ids(C.sortOutbox([M('no-ts', { ts: undefined }), M('x')])), ['x', 'no-ts']);
  for (const none of [undefined, null, []]) assert.deepEqual(C.sortOutbox(none), [], JSON.stringify(none));
});

test('sortOutbox follows the order of outboxPeople and keeps each person together', () => {
  // Jose and José are two people whose names sort as equal: their items must not mix.
  const list = [M('1', { to: 'José', ts: NOW - 4 * H }), M('2', { to: 'Jose', ts: NOW - 3 * H }), M('3', { to: 'José', ts: NOW - 2 * H }), M('4', { to: 'jose', ts: NOW - H }), M('5', { to: 'bob' })];
  const out = C.sortOutbox(list);
  assert.deepEqual(ids(out), ['5', '4', '2', '3', '1']);
  assert.deepEqual(keysOf(out), C.outboxPeople(list).map((p) => p.key));
  assert.deepEqual(keysOf(C.sortOutbox(BOX)), C.outboxPeople(BOX, { showSent: true }).map((p) => p.key));
});

test('non-Latin names group and sort without throwing', () => {
  const list = [
    M('1', { to: 'أحمد علي' }), M('2', { to: '田中' }), M('3', { to: 'Ελένη' }), M('4', { to: 'أحمد   علي', ts: NOW }),
    M('5', { to: '👩‍💻' }), M('6', { to: 'Zoë' }), M('7', { to: '' }), M('8', { to: 'Иван' }), M('9', { to: '\u0000\uD800' }),
  ];
  const people = C.outboxPeople(list);
  assert.equal(people.length, 8);
  assert.deepEqual(people.find((p) => p.key === 'أحمد علي'), { key: 'أحمد علي', name: 'أحمد علي', unsent: 2, total: 2 });
  // The order is a total one: the same for any order of the list.
  assert.deepEqual(C.outboxPeople([...list].reverse()).map((p) => p.key), people.map((p) => p.key));
  const out = C.sortOutbox(list);
  assert.equal(out.length, list.length);
  assert.deepEqual(keysOf(out), people.map((p) => p.key));
  assert.deepEqual(ids(out.filter((it) => C.personKey(it.to) === 'أحمد علي')), ['4', '1']);
});

test('the outbox functions leave their input as it was', () => {
  const make = () => [M('b', { to: 'Zed' }), M('a', { to: 'ahmed ali', sent_at: NOW }), M('c', { to: 'Ahmed  Ali', ts: NOW })];
  // Frozen, items and list: the core runs in strict mode, so a write would throw.
  const list = Object.freeze(make().map((it) => Object.freeze(it)));
  const opts = Object.freeze({ person: 'ahmed ali', showSent: true });
  C.outboxPeople(list, opts);
  C.outboxCounts(list);
  C.sortOutbox(list);
  for (const it of list) C.outboxPasses(it, opts);
  assert.deepEqual(list, make());
  assert.deepEqual(opts, { person: 'ahmed ali', showSent: true });
  // What comes back is the caller's to change.
  const people = C.outboxPeople(list, opts);
  people[0].name = 'changed'; people.pop();
  assert.deepEqual(names(C.outboxPeople(list, opts)), ['Ahmed Ali', 'Zed']);
});

test('Merge: only an open pull request, and the question says what speaks against it', () => {
  assert.equal(C.canMerge({ pr_state: 'open', pr_url: 'u' }), true);
  for (const s of [{ pr_state: 'merged', pr_url: 'u' }, { pr_state: 'closed', pr_url: 'u' }, { pr_state: 'open', pr_url: '' }, {}]) assert.equal(C.canMerge(s), false, JSON.stringify(s));
  const s = { n: 19, goal: 'Contacts', pr_number: 61 };
  assert.match(C.mergeQuestion(s, { base: 'feature/x', number: 61, doubts: [] }), /#61 of session 19 .* into feature\/x\?[^]*nothing blocks it/);
  const q = C.mergeQuestion(s, { base: 'feature/x', number: 61, doubts: ['It is a draft.', 'No review has checked it.'] });
  assert.match(q, /• It is a draft\.\n• No review/); assert.doesNotMatch(q, /nothing blocks/);
});

// ---------- Reply: a person's answer for the session (v4.9) ----------

test('replyText: the answer first, then whose words they are and what they answer', () => {
  const it = { to: ' Ahmed  Ali ', via: 'WhatsApp', text: 'Hi Ahmed,\n\nthe PRD is ready.' };
  assert.equal(C.replyText(it, '  Signed.\nGo ahead. \n'), 'Ahmed Ali replied (WhatsApp):\n\nSigned.\nGo ahead.\n\n(These are their words, pasted by me. They answer the message you wrote for them: "Hi Ahmed, the PRD is ready.")');
  assert.equal(C.replyText({ text: '' }, 'Yes'), 'They replied:\n\nYes\n\n(These are their words, pasted by me.)');
  assert.ok(C.replyText({ to: 'أحمد علي', via: 'واتساب', text: 'مرحبا' }, 'تم التوقيع').startsWith('أحمد علي replied (واتساب):\n\nتم التوقيع\n\n'));
  for (const nothing of ['', '  \n ', null, undefined]) assert.equal(C.replyText(it, nothing), '');
});

test('replyText: a long message is quoted by its start, never cut inside a character', () => {
  const quoted = (text) => C.replyText({ to: 'A', text }, 'ok').match(/for them: "(.*)"\)$/)[1];
  assert.equal(quoted('x'.repeat(160)), 'x'.repeat(160));
  assert.equal(quoted('🙏'.repeat(161)), '🙏'.repeat(160) + '…');
});

test('replyRefusal tells the closed, the not listening and the uncertain apart', () => {
  assert.equal(C.replyRefusal('Session is closed'), 'closed');
  assert.equal(C.replyRefusal('This session is not listening — run `mewo install` on the PC and send a message from the PC once'), 'asleep');
  for (const e of ['', undefined, 'No answer from the Mac app', 'No answer from office', 'The daemon did not answer', 'The console process did not answer', 'Resource temporarily unavailable (os error 35)']) assert.equal(C.replyRefusal(e), 'unsure', String(e));
  for (const e of ['The daemon is not running', 'office is not connected', 'not a console command', 'Claude is running agents at high effort — read-only until it finishes']) assert.equal(C.replyRefusal(e), 'no', e);
});

test('relayState: off, connected, connecting, and down once there is a reason', () => {
  const words = (d) => C.relayState(d)[1];
  assert.equal(words(null), 'off');
  assert.equal(words({ relay: '' }), 'off');
  assert.equal(words({ relay: 'wss://r', relay_up: true, relay_error: '' }), 'connected');
  assert.equal(words({ relay: 'wss://r', relay_up: false, relay_error: '' }), 'connecting…');
  assert.equal(words({ relay: 'wss://r', relay_up: false, relay_error: 'no answer' }), 'down');
  // An older daemon gives no reason.
  assert.equal(words({ relay: 'wss://r', relay_up: false }), 'down');
});

// ---------- the Sessions view (v4.11) ----------

test('deskGroups: what needs you first, then at work, broken off, still open; closed only when asked', () => {
  const list = [
    S('idle'), S('old', { state: 'ended', last_ts: NOW - 2 * DAY }), S('shut', { state: 'ended' }), S('work', { state: 'working' }),
    S('ask', { state: 'waiting' }), S('prompt', { state: 'working', last_ts: NOW }), S('err', { outcome: 'failed' }),
    S('crash', { state: 'ended', outcome: 'gone' }), S('oldcrash', { state: 'ended', outcome: 'gone', last_ts: NOW - 2 * DAY }), S('halt', { outcome: 'stopped' }),
  ];
  const show = (closed) => C.deskGroups(list, new Set(['prompt']), NOW, closed).map((g) => [g.key, ids(g.sessions)]);
  assert.deepEqual(show(false), [['needs', ['prompt', 'ask']], ['working', ['work']], ['failed', ['crash', 'err']], ['idle', ['halt', 'idle']]]);
  assert.deepEqual(show(true).at(-1), ['closed', ['shut']]);
  assert.deepEqual(C.deskGroups([], new Set(), NOW, true), []);
});

test('deskActions: what can be done follows the state and the place', () => {
  const a = (o, place = '') => C.deskActions(S('x', o), place);
  assert.deepEqual(a({ state: 'working' }, 'terminal'), { retry: '', reopen: false, cancel: true, show: 'terminal', write: true });
  assert.equal(a({ state: 'working' }, 'background').show, '');
  assert.equal(a({ outcome: 'failed', listening: true }, 'vscode').retry, 'wake');
  // Failed, but nothing listens: its own window is the way.
  assert.deepEqual([a({ outcome: 'failed' }, 'vscode').retry, a({ outcome: 'failed' }, 'vscode').write], ['', false]);
  for (const outcome of ['failed', 'gone', 'restart']) assert.equal(a({ state: 'ended', outcome }).retry, 'resume', outcome);
  assert.deepEqual([a({ state: 'ended', outcome: 'stopped' }).retry, a({ state: 'ended', outcome: 'stopped' }).reopen], ['', true]);
  // Mewo sees to it by itself.
  assert.equal(a({ state: 'ended', outcome: 'failed', retrying: true }).retry, '');
  assert.equal(a({ state: 'ended' }).cancel, false);
  assert.equal(a({ state: 'working', read_only: true }).write, false);
  assert.equal(a({ window: 12 }, 'terminal').show, 'window');
  assert.equal(a({ desktop: 'local_1' }).show, 'desktop');
  // Nothing on another computer's session.
  assert.deepEqual(a({ state: 'working', peer: true }, 'terminal'), { retry: '', reopen: false, show: '', cancel: false, write: false });
});

test('requestText: the question with its options, or what is asked for', () => {
  const q = { kind: 'question', title: 'Question', questions: [{ question: 'Which one?', options: [{ label: 'A', description: 'the first' }, 'B'] }, { question: 'And?', multiSelect: true, options: [] }] };
  assert.equal(C.requestText(q), 'Which one?\n1. A: the first\n2. B\n\nAnd? (more than one can be picked)');
  assert.equal(C.requestText({ kind: 'permission', title: 'Run a command', tool: 'Bash', detail: 'npm test' }), 'Run a command\nBash\nnpm test');
  assert.equal(C.requestText({ kind: 'plan', title: 'Plan', detail: 'Plan' }), 'Plan');
  assert.equal(C.requestText(null), '');
});

test('cancelQuestion: says what is lost, and never offers "Cancel" as the way to cancel', () => {
  const q = C.cancelQuestion({ id: 'a', title: 'Fix login' }, { doubts: ['It is blocked.', 'It is still at work.'] });
  assert.match(q, /^End the session "Fix login" now\?/); assert.match(q, /• It is blocked\.\n• It is still at work\./); assert.match(q, /OK ends it\.$/);
  assert.doesNotMatch(C.cancelQuestion({ id: 'a' }, {}), /•|[Cc]ancel/);
});

test('agentsNote: only while it waits for its agents (v4.13)', () => {
  assert.equal(C.agentsNote(S('a', { state: 'working', agents: 1 })), 'Waiting for 1 agent');
  assert.equal(C.agentsNote(S('a', { state: 'working', agents: 2 })), 'Waiting for 2 agents');
  assert.equal(C.agentsNote(S('a', { state: 'working' })), '');
  assert.equal(C.agentsNote(S('a', { state: 'waiting', agents: 2 })), '');
  assert.equal(C.deskGroup(S('a', { state: 'working', agents: 2 }), new Set(), NOW, false), 'working');
});

// ---------- writing to a session (v4.15) ----------

test('fontStep: one step at a time, never past the ends, 0 is the original', () => {
  assert.equal(C.fontStep(1, 1), 1.15); assert.equal(C.fontStep(1, -1), 0.85);
  assert.equal(C.fontStep(2, 1), 2); assert.equal(C.fontStep(0.85, -1), 0.85);
  assert.equal(C.fontStep(1.75, 0), 1); assert.equal(C.fontStep('nonsense', 1), 1.15);
});

test('withQuote: the quote goes under what is written, with room below', () => {
  assert.equal(C.withQuote('', 'one\n\ntwo '), '> one\n>\n> two\n\n');
  assert.equal(C.withQuote('Hi  ', 'x'), 'Hi\n\n> x\n\n');
  assert.equal(C.withQuote('Hi', '  '), 'Hi');
  assert.ok(C.withQuote('', 'a'.repeat(5000)).length < 2010);
});

test('quoteStart: the prose up to the first code block or table, at most 240 characters', () => {
  assert.equal(C.quoteStart('Do this:\n```\nrm x\n```\nthen'), 'Do this:');
  assert.equal(C.quoteStart('| a | b |'), '| a | b |');
  assert.equal([...C.quoteStart('ب'.repeat(300))].length, 241);
});

test('quoteParts: quotes apart from the words', () => {
  assert.deepEqual(C.quoteParts('> a\n>\n> b\n\nYes\nplease'), [{ quote: true, text: 'a\n\nb' }, { quote: false, text: 'Yes\nplease' }]);
  assert.deepEqual(C.quoteParts('x >y\n>z'), [{ quote: false, text: 'x >y\n>z' }]);
});

const CMDS = [{ name: 'compact', window: true }, { name: 'code-review', aliases: ['review'] }, { name: 'figma:figma-use' }, { name: 'prototype' }];
test('slashQuery: only while the first word is written', () => {
  assert.equal(C.slashQuery('/', 1), ''); assert.equal(C.slashQuery('/Co', 3), 'co');
  for (const [t, at] of [['/co x', 5], ['a /co', 5], ['/Users/x', 8], ['', 0]]) assert.equal(C.slashQuery(t, at), null, t);
});
test('slashMatches: names, aliases and parts; what only a window takes comes last and only when typed for', () => {
  const m = (q) => C.slashMatches(CMDS, q).map((c) => c.name);
  assert.deepEqual(m(''), ['btw', 'code-review', 'figma:figma-use', 'prototype']);
  assert.deepEqual(m('co'), ['code-review', 'compact']);
  assert.deepEqual(m('review'), ['code-review']); assert.deepEqual(m('use'), ['figma:figma-use']); assert.deepEqual(m('zzz'), []);
});
test('slashCommand and btwQuestion', () => {
  assert.equal(C.slashCommand(CMDS, '/compact now').window, true);
  assert.equal(C.slashCommand(CMDS, '/REVIEW').name, 'code-review');
  for (const t of ['/compact/x', 'compact', '/nope']) assert.equal(C.slashCommand(CMDS, t), null, t);
  assert.equal(C.btwQuestion('/btw why\nso?'), 'why\nso?'); assert.equal(C.btwQuestion('/btw'), ''); assert.equal(C.btwQuestion('/btwx a'), null);
});

// ---------- the Reports tab (v4.17) ----------

test('reportState: a merged session that left something for you is not finished', () => {
  const merged = { plan: { pr_state: 'merged' }, reviews: [] }, report = { ts: 1, text: 'Session 33 merged: pull request #67.' };
  const of = (o, g = merged) => C.reportState(g, { status: 'ended', report, ...o });
  assert.deepEqual([of({}).t, !!of({}).need], ['Merged', false]);
  const closed = of({ waits: true }), open = of({ waits: true, status: 'idle' });
  assert.deepEqual([closed.t, closed.need, open.t, open.need], ['Waiting for you', true, 'Waiting for you', true]);
  assert.match(closed.why, /merged, but .*its window is closed/);
  assert.match(open.why, /Answer in its Terminal window/);
  // What goes on now comes first.
  assert.equal(of({ waits: true, status: 'busy' }).t, 'Working');
  assert.equal(of({ waits: true, status: 'waiting' }).t, 'Needs your answer');
  assert.equal(C.reportState({ plan: null, reviews: [{ kind: 'review', report }] }, undefined).t, 'Reported');
});

test('outcomeNote: a window that Mewo closed says so', () => {
  assert.match(C.outcomeNote(S('a', { state: 'ended', outcome: 'tidied' })), /^Mewo closed its window/);
  assert.equal(C.statusOf(S('a', { state: 'ended', outcome: 'tidied' })), 'ended');
});

// ---------- v4.18 ----------

test('noPrompt: ready, without a prompt, not held back', () => {
  const s = (n, effective, prompt = '') => ({ n, effective, prompt });
  const plan = [s(24, 'blocked'), s(25, 'ready'), s(26, 'waiting'), s(27, 'ready', 'Build it'), s(28, 'ready', '  '), s(31, 'ready')];
  assert.deepEqual(C.noPrompt(plan, []), [25, 28, 31]);
  assert.deepEqual(C.noPrompt(plan, [28]), [25, 31]);
  assert.deepEqual(C.noPrompt(undefined, undefined), []);
  assert.equal(C.noPromptText([]), '');
  assert.match(C.noPromptText([25]), /^Session 25 has no prompt yet/);
  assert.match(C.noPromptText([25, 28, 31]), /^Sessions 25, 28 and 31 have no prompt yet/);
});

// ---------- v4.20 ----------

test('planLabel: a session on hold says so, and is not one that can start', () => {
  const s = (status, effective = 'blocked') => ({ status, effective });
  for (const cell of ['**On hold** (question 103)', 'On hold', 'on hold: waits for an answer', '**On hold** (question 103) and **Blocked** (question 102)']) assert.equal(C.planLabel(s(cell)), 'ON HOLD', cell);
  for (const cell of ['Blocked: no key', '**Blocked** (on hold)', 'On holding']) assert.equal(C.planLabel(s(cell)), 'BLOCKED', cell);
  // Its pull request is open: that is where it stands.
  assert.equal(C.planLabel(s('On hold', 'review')), 'IN REVIEW');
  assert.equal(C.planLabel(s('Not started', 'ready')), 'READY');
  assert.equal(C.planLabel({}), '');
});

test('whoMerges: nobody but you while Merge on pass is off', () => {
  assert.equal(C.whoMerges({ review: true, merge_on_pass: false }), 'Claude checks, you merge');
  assert.equal(C.whoMerges({ review: false, merge_on_pass: false }), 'you merge');
  assert.equal(C.whoMerges({ review: true, merge_on_pass: true }), 'Claude checks and merges');
  assert.equal(C.whoMerges({ review: false, merge_on_pass: true }), 'each session merges its own');
  assert.equal(C.whoMerges(undefined), 'Claude checks, you merge');
});
