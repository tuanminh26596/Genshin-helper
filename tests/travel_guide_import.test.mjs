// Deterministic offline unit tests for Travel Guide backup import in extension/importer.js
// and READ_APPSAMPLE_TAB filterIds support in extension/background.js.
// Zero npm dependencies; runs via: node tests/travel_guide_import.test.mjs
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const IMPORTER_JS = readFileSync(join(ROOT, 'extension/importer.js'), 'utf8');
const BACKGROUND_JS = readFileSync(join(ROOT, 'extension/background.js'), 'utf8');

class FakeClassList {
  constructor() {
    this.set = new Set();
  }
  add(...names) { names.forEach((n) => this.set.add(n)); }
  remove(...names) { names.forEach((n) => this.set.delete(n)); }
  toggle(name, force) {
    if (force === undefined) {
      if (this.set.has(name)) { this.set.delete(name); return false; }
      this.set.add(name); return true;
    }
    if (force) this.set.add(name);
    else this.set.delete(name);
    return Boolean(force);
  }
  contains(name) { return this.set.has(name); }
}

class FakeElement {
  constructor(id = '') {
    this.id = id;
    this.hidden = false;
    this.disabled = false;
    this.checked = false;
    this.textContent = '';
    this.value = '';
    this.className = '';
    this.dataset = {};
    this.style = {};
    this.files = [];
    this.attributes = {};
    this.listeners = new Map();
    this.classList = new FakeClassList();
    this.children = [];
    this.parentLabel = new Map();
  }
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }
  setAttribute(k, v) { this.attributes[k] = String(v); }
  getAttribute(k) { return this.attributes[k] ?? null; }
  querySelector() { return null; }
  querySelectorAll() { return []; }
  closest() { return this.closestTarget || new FakeElement(); }
  appendChild(el) { this.children.push(el); return el; }
  append(...els) { this.children.push(...els); }
  click() {}
  remove() {}
  async dispatchChangeWithFile(fileObj) {
    this.files = [fileObj];
    const fns = this.listeners.get('change') || [];
    for (const fn of fns) await fn({ target: this });
  }
}

async function flushMicrotasks(rounds = 8) {
  for (let i = 0; i < rounds; i += 1) {
    await new Promise((r) => setImmediate(r));
  }
}

function createImporterHarness({ bgHandler, permHandler, target = 'hoyolab' } = {}) {
  const elements = new Map();
  const getEl = (id) => {
    if (!elements.has(id)) elements.set(id, new FakeElement(id));
    return elements.get(id);
  };
  const dropzoneLabel = new FakeElement('dropzone-appsample');
  getEl('input-appsample-file').closestTarget = dropzoneLabel;
  const kyDropzoneLabel = new FakeElement('dropzone-kongying');
  getEl('input-kongying-file').closestTarget = kyDropzoneLabel;

  const events = [];
  const bgCalls = [];
  const permCalls = [];

  const document = {
    getElementById: (id) => getEl(id),
    createElement: (tag) => new FakeElement(tag),
    body: new FakeElement('body')
  };

  const defaultBg = (msg) => {
    if (msg.kind === 'API_REQUEST' && msg.path === '/status') {
      return { ok: true, data: {} };
    }
    if (msg.kind === 'API_REQUEST' && msg.path === '/cross_map_import_history') {
      return { ok: true, data: { snapshots: [] } };
    }
    if (msg.kind === 'GET_BROWSER_INSTANCE_ID') {
      return { ok: true, browserInstanceId: 'inst-test' };
    }
    if (msg.kind === 'HOYOLAB_GET_MARKED') {
      return { ok: true, loggedIn: true, tabId: 11, accountId: 'acct-1', markedByMap: {} };
    }
    if (msg.kind === 'READ_APPSAMPLE_TAB' && msg.checkOnly) {
      return { ok: true, loggedIn: false, catalogReady: true, foundIds: [], tabId: 22 };
    }
    if (msg.kind === 'READ_KONGYING_TAB') {
      return { ok: false, noTab: true };
    }
    return { ok: false, error: `unhandled:${msg.kind}` };
  };

  const chrome = {
    runtime: {
      lastError: null,
      sendMessage(msg, cb) {
        bgCalls.push(msg);
        events.push(`bg:${msg.kind}`);
        const custom = bgHandler ? bgHandler(msg) : undefined;
        const reply = custom === undefined ? defaultBg(msg) : custom;
        Promise.resolve(reply).then((res) => cb(res));
      }
    },
    storage: {
      local: {
        get(_keys, cb) { cb({}); },
        set(_obj, cb) { if (cb) cb(); }
      }
    }
  };

  const browser = {
    permissions: {
      request(opts) {
        permCalls.push(opts);
        events.push('perm:request');
        return Promise.resolve(permHandler ? permHandler(opts) : true);
      }
    }
  };

  const GHI18n = {
    init: async () => {},
    applyDom: () => {},
    getLang: () => 'en',
    setLang: async () => {},
    t: (key, params = {}) => `${key}${Object.keys(params).length ? JSON.stringify(params) : ''}`
  };

  const context = {
    window: { GHI18n },
    document,
    chrome,
    browser,
    GHI18n,
    console,
    setTimeout,
    clearTimeout,
    URL: { createObjectURL: () => 'blob:x', revokeObjectURL: () => {} },
    Blob: class FakeBlob {}
  };
  context.window.document = document;
  vm.createContext(context);
  vm.runInContext(IMPORTER_JS, context, { filename: 'extension/importer.js' });

  return {
    getEl,
    events,
    bgCalls,
    permCalls,
    async init() {
      await flushMicrotasks();
      if (target !== 'hoyolab') {
        const tgtBtn = getEl(`tgt-tab-${target}`);
        const fns = tgtBtn.listeners.get('click') || [];
        for (const fn of fns) fn();
        await flushMicrotasks();
      }
      bgCalls.length = 0;
      permCalls.length = 0;
      events.length = 0;
    },
    async uploadJson(text) {
      const file = {
        text: async () => {
          events.push('file:text');
          return text;
        }
      };
      await getEl('input-appsample-file').dispatchChangeWithFile(file);
      await flushMicrotasks(16);
    }
  };
}

async function runImporterTests() {
  // 1. Partial Travel Guide resolution (incl. level 0 + retired ID + invalid keys filtered)
  {
    const h = createImporterHarness({
      bgHandler(msg) {
        if (msg.kind === 'READ_APPSAMPLE_TAB' && !msg.checkOnly) {
          return {
            ok: true,
            loggedIn: false,
            catalogReady: true,
            tabId: 22,
            foundIds: [],
            markers: [
              { id: 101207, type: 'o52', mid: 2, level: 5, lng: -0.126, lat: 0.804, meta: '' },
              { id: 104508, type: 'o841', mid: 2, level: 0, lng: -0.139, lat: 0.778, meta: '' },
              { id: 2587, type: 'o3', mid: 2, level: 4, lng: 0.435, lat: 0.249, meta: '' }
            ]
          };
        }
        if (msg.kind === 'API_REQUEST' && msg.path === '/cross_map_import_preview') {
          return {
            ok: true,
            data: {
              ok: true,
              source: 'appsample',
              target: 'hoyolab',
              maps: [{ map_id: 2, map_name: 'Teyvat', source_count: 2, exact_ids: [1, 2], high_ids: [], medium_ids: [], ambiguous_ids: [], already_marked_count: 0, unmatched_count: 0, rmse_px: 0.04 }],
              totals: { source_pins: 2, already_marked: 0, exact: 2, high: 0, medium: 0, ambiguous: 0, unmatched: 0, category_counts: {} }
            }
          };
        }
        return undefined;
      }
    });
    await h.init();
    await h.uploadJson(JSON.stringify({
      version: 'tg-test',
      exportedAt: 1766080000000,
      collected: {
        '101207': 1766000000000,
        '104508': 1766000000001,
        '999999': 1766000000002, // retired/missing
        'bad': 1766000000003,
        '0': 1766000000004,
        '-5': 1766000000005,
        '42': 'not-a-timestamp',
        '43': null
      }
    }));

    // Firefox MV3 gesture invariant: permissions.request must fire synchronously before file.text()
    assert.strictEqual(h.events[0], 'perm:request');
    assert.strictEqual(h.events[1], 'file:text');
    assert.deepStrictEqual(
      Array.from(h.permCalls[0].origins),
      ['https://genshin-impact-map.appsample.com/*', 'https://act.hoyolab.com/*']
    );

    const readCall = h.bgCalls.find((c) => c.kind === 'READ_APPSAMPLE_TAB' && !c.checkOnly);
    assert.ok(readCall, 'Expected READ_APPSAMPLE_TAB call');
    assert.deepStrictEqual(Array.from(readCall.filterIds), [101207, 104508, 999999]);
    assert.strictEqual(readCall.includeCatalog, undefined);

    const previewCall = h.bgCalls.find((c) => c.kind === 'API_REQUEST' && c.path === '/cross_map_import_preview');
    assert.ok(previewCall, 'Expected /cross_map_import_preview call');
    assert.strictEqual(previewCall.body.source, 'appsample');
    assert.deepStrictEqual(Array.from(previewCall.body.found_ids), [101207, 104508, 999999]);
    assert.strictEqual(previewCall.body.markers.length, 3);

    const banner = h.getEl('source-banner');
    assert.strictEqual(banner.hidden, false);
    assert.strictEqual(banner.className, 'banner is-success');
    assert.strictEqual(
      banner.textContent,
      'importer.appsample.travel_guide_loaded_partial{"resolved":2,"total":3,"missing":1}'
    );
  }

  // 2. Full resolution (0 missing)
  {
    const h = createImporterHarness({
      bgHandler(msg) {
        if (msg.kind === 'READ_APPSAMPLE_TAB' && !msg.checkOnly) {
          return {
            ok: true,
            catalogReady: true,
            tabId: 22,
            foundIds: [],
            markers: [{ id: 101207, type: 'o52', mid: 2, level: 5, lng: -0.126, lat: 0.804, meta: '' }]
          };
        }
        if (msg.kind === 'API_REQUEST' && msg.path === '/cross_map_import_preview') {
          return {
            ok: true,
            data: {
              ok: true,
              source: 'appsample',
              target: 'hoyolab',
              maps: [{ map_id: 2, map_name: 'Teyvat', source_count: 1, exact_ids: [1], high_ids: [], medium_ids: [], ambiguous_ids: [], already_marked_count: 0, unmatched_count: 0, rmse_px: 0.04 }],
              totals: { source_pins: 1, already_marked: 0, exact: 1, high: 0, medium: 0, ambiguous: 0, unmatched: 0, category_counts: {} }
            }
          };
        }
        return undefined;
      }
    });
    await h.init();
    await h.uploadJson(JSON.stringify({ version: 'tg-test', collected: { '101207': 1766000000000 } }));
    assert.strictEqual(h.getEl('source-banner').textContent, 'importer.appsample.travel_guide_loaded{"count":1}');
  }

  // 3. Empty backup
  {
    const h = createImporterHarness();
    await h.init();
    await h.uploadJson(JSON.stringify({ version: 'tg-test', collected: {} }));
    assert.strictEqual(h.bgCalls.some((c) => c.kind === 'READ_APPSAMPLE_TAB' && !c.checkOnly), false);
    assert.strictEqual(h.getEl('source-banner').textContent, 'importer.appsample.travel_guide_empty');
  }

  // 4. No AppSample tab open
  {
    const h = createImporterHarness({
      bgHandler(msg) {
        if (msg.kind === 'READ_APPSAMPLE_TAB' && !msg.checkOnly) {
          return { ok: false, noTab: true, error: 'No open Appsample tab found' };
        }
        return undefined;
      }
    });
    await h.init();
    await h.uploadJson(JSON.stringify({ version: 'tg-test', collected: { '101207': 1766000000000 } }));
    assert.strictEqual(h.getEl('source-banner').textContent, 'importer.appsample.travel_guide_need_tab{"count":1}');
  }

  // 5. Catalog not finished loading
  {
    const h = createImporterHarness({
      bgHandler(msg) {
        if (msg.kind === 'READ_APPSAMPLE_TAB' && !msg.checkOnly) {
          return { ok: true, catalogReady: false, tabId: 22, foundIds: [], markers: [] };
        }
        return undefined;
      }
    });
    await h.init();
    await h.uploadJson(JSON.stringify({ version: 'tg-test', collected: { '101207': 1766000000000 } }));
    assert.strictEqual(h.getEl('source-banner').textContent, 'importer.status.appsample_loading');
  }

  // 6. Zero resolved IDs
  {
    const h = createImporterHarness({
      bgHandler(msg) {
        if (msg.kind === 'READ_APPSAMPLE_TAB' && !msg.checkOnly) {
          return {
            ok: true,
            catalogReady: true,
            tabId: 22,
            foundIds: [],
            markers: [{ id: 2587, type: 'o3', mid: 2, level: 4, lng: 0.435, lat: 0.249, meta: '' }]
          };
        }
        return undefined;
      }
    });
    await h.init();
    await h.uploadJson(JSON.stringify({ version: 'tg-test', collected: { '999999': 1766000000000 } }));
    assert.strictEqual(h.getEl('source-banner').textContent, 'importer.appsample.travel_guide_none_resolved{"count":1}');
  }

  // 7. Preview failure preserves error banner (not overwritten by loaded banner)
  {
    const h = createImporterHarness({
      bgHandler(msg) {
        if (msg.kind === 'READ_APPSAMPLE_TAB' && !msg.checkOnly) {
          return {
            ok: true,
            catalogReady: true,
            tabId: 22,
            foundIds: [],
            markers: [{ id: 101207, type: 'o52', mid: 2, level: 5, lng: -0.126, lat: 0.804, meta: '' }]
          };
        }
        if (msg.kind === 'API_REQUEST' && msg.path === '/cross_map_import_preview') {
          return { ok: false, error: 'backend_boom' };
        }
        return undefined;
      }
    });
    await h.init();
    await h.uploadJson(JSON.stringify({ version: 'tg-test', collected: { '101207': 1766000000000 } }));
    assert.strictEqual(h.getEl('source-banner').className, 'banner is-error');
    assert.strictEqual(h.getEl('source-banner').textContent, 'importer.err.preview_failed{"error":"backend_boom"}');
  }

  // 8. Normal Appsample JSON takes precedence over `collected` and skips READ_APPSAMPLE_TAB
  {
    const h = createImporterHarness({
      bgHandler(msg) {
        if (msg.kind === 'API_REQUEST' && msg.path === '/cross_map_import_preview') {
          return { ok: true, data: { ok: true, source: 'appsample', target: 'hoyolab', maps: [{ map_id: 2, map_name: 'Teyvat', source_count: 1, exact_ids: [1], high_ids: [], medium_ids: [], ambiguous_ids: [], already_marked_count: 0, unmatched_count: 0, rmse_px: 0.01 }], totals: { source_pins: 1, already_marked: 0, exact: 1, high: 0, medium: 0, ambiguous: 0, unmatched: 0, category_counts: {} } } };
        }
        return undefined;
      }
    });
    await h.init();
    await h.uploadJson(JSON.stringify({
      found_ids: [301],
      collected: { '101207': 1766000000000 },
      markers: [{ id: 301, type: 'o5', mapId: 2, level: 6, lng: 0.432, lat: 0.246 }]
    }));
    assert.strictEqual(h.bgCalls.some((c) => c.kind === 'READ_APPSAMPLE_TAB' && !c.checkOnly), false);
    const previewCall = h.bgCalls.find((c) => c.kind === 'API_REQUEST' && c.path === '/cross_map_import_preview');
    assert.deepStrictEqual(Array.from(previewCall.body.found_ids), [301]);
  }

  // 9. JSON null shows invalid_file cleanly (no TypeError)
  {
    const h = createImporterHarness();
    await h.init();
    await h.uploadJson('null');
    assert.strictEqual(h.getEl('source-banner').className, 'banner is-error');
    assert.strictEqual(h.getEl('source-banner').textContent, 'importer.appsample.invalid_file');
  }
}

async function runBackgroundFilterIdsTests() {
  const start = BACKGROUND_JS.indexOf("  if (msg.kind === 'READ_APPSAMPLE_TAB') {");
  const end = BACKGROUND_JS.indexOf("  if (msg.kind === 'READ_KONGYING_TAB') {");
  assert.ok(start > 0 && end > start, 'Failed to locate READ_APPSAMPLE_TAB block in background.js');
  const handlerSrc = BACKGROUND_JS.slice(start, end);

  const sampleCatalog = [
    { id: '2587', type: 'o3', mapId: 2, level: 4, position: { x: 0.43571, y: 0.24999 } },
    { id: '301', type: 'o5', mapId: 2, level: 6, position: { x: 0.43245, y: 0.24676 } },
    { id: '104508', type: 'o841', mapId: 2, level: 0, position: { x: -0.13961, y: 0.77811 } },
    { id: '15130', type: 'o185', mapId: 2, level: 3, position: { x: 0.42691, y: -0.31293 } },
    { id: '9999', type: 'o17', mapId: 2, level: 5, position: { x: 0.1, y: 0.2 } }
  ];
  const fakeAppCtx = {
    catalog: { all: sampleCatalog },
    store: { getState: () => ({ found: new Set([301]) }) },
    data: { config: { rules: { progressMinLevel: 5 } } }
  };
  const fakeLeaflet = { __reactFiber$1: { memoizedProps: { value: fakeAppCtx }, return: null } };

  const invokeBg = (msg) => new Promise((resolveReply) => {
    const context = {
      msg,
      sendResponse: resolveReply,
      chrome: {
        runtime: { lastError: null },
        tabs: { query: (_q, cb) => cb([{ id: 7, active: true }]) }
      },
      EXT: {
        scripting: {
          executeScript: async ({ func, args }) => {
            const innerCtx = {
              document: {
                querySelector: (sel) => (sel === '.leaflet-container' ? fakeLeaflet : null),
                documentElement: null,
                getElementById: () => null,
                body: null
              },
              localStorage: { getItem: () => null },
              crypto: null,
              TextEncoder,
              Set,
              Map,
              Array,
              Object,
              Number,
              String,
              Boolean,
              JSON,
              Uint8Array
            };
            const fn = vm.runInNewContext(`(${func.toString()})`, innerCtx);
            const result = await fn(...args);
            return [{ result }];
          }
        }
      },
      Array,
      Number,
      Boolean,
      console
    };
    vm.runInNewContext(`(function(){ ${handlerSrc} })()`, context);
  });

  // With filterIds: preserves level 0 + level 3 + o3 anchor, excludes unmarked 9999, keeps foundIds as tab's [301]
  const filtered = await invokeBg({ kind: 'READ_APPSAMPLE_TAB', filterIds: ['104508', 15130, 0, -2, 'bad'] });
  assert.strictEqual(filtered.ok, true);
  assert.strictEqual(filtered.catalogReady, true);
  assert.deepStrictEqual(Array.from(filtered.foundIds), [301]);
  assert.ok(Array.isArray(filtered.markers), 'filterIds must return compact row array');
  assert.deepStrictEqual(
    Array.from(filtered.markers, (m) => m.id).sort((a, b) => a - b),
    [2587, 15130, 104508]
  );

  // Even when includeCatalog=true is also passed, filterIds keeps row-array mode & level-0 inclusion
  const both = await invokeBg({ kind: 'READ_APPSAMPLE_TAB', includeCatalog: true, filterIds: [104508] });
  assert.ok(Array.isArray(both.markers));
  assert.deepStrictEqual(Array.from(both.markers, (m) => m.id).sort((a, b) => a - b), [2587, 104508]);

  // Without filterIds & includeCatalog=true: existing columnar behavior unchanged (excludes level 0/3)
  const col = await invokeBg({ kind: 'READ_APPSAMPLE_TAB', includeCatalog: true });
  assert.ok(col.markers && col.markers.data && Array.isArray(col.markers.data.id));
  assert.deepStrictEqual(Array.from(col.markers.data.id).sort((a, b) => a - b), [301, 2587, 9999]);

  // With empty filterIds: returns only o3 anchors without throwing
  const empty = await invokeBg({ kind: 'READ_APPSAMPLE_TAB', filterIds: [] });
  assert.ok(Array.isArray(empty.markers));
  assert.deepStrictEqual(Array.from(empty.markers, (m) => m.id), [2587]);
}

function runTravelGuideReaderTests() {
  const require = createRequire(import.meta.url);
  const reader = require(join(ROOT, 'extension', 'travel_guide_reader.js'));

  // 1. Snappy literal + copy-1 offset
  const snappyOk = reader.snappyDecompress(new Uint8Array([8, (3 << 2), 97, 98, 99, 100, 0x01, 4]));
  assert.strictEqual(Buffer.from(snappyOk).toString('utf8'), 'abcdabcd');
  assert.strictEqual(reader.snappyDecompress(new Uint8Array([8, 0x01, 0])), null);

  const encVarint = (v) => {
    const out = [];
    let n = v;
    do {
      let b = n & 0x7f;
      n = Math.floor(n / 128);
      if (n > 0) b |= 0x80;
      out.push(b);
    } while (n > 0);
    return out;
  };
  const tgKey = (name) => Buffer.concat([
    Buffer.from('_overwolf-extension://odlnhhbjjgfmdpcnighjmhgeekgmcdneppoaohim\x00', 'utf8'),
    Buffer.from([1]),
    Buffer.from(name, 'latin1')
  ]);
  const lsLatin1 = (s) => Buffer.concat([Buffer.from([1]), Buffer.from(s, 'latin1')]);
  const lsUtf16 = (s) => Buffer.concat([Buffer.from([0]), Buffer.from(s, 'utf16le')]);
  const u64le = (v) => {
    const b = Buffer.alloc(8);
    b.writeBigUInt64LE(BigInt(v));
    return b;
  };
  const u32le = (v) => {
    const b = Buffer.alloc(4);
    b.writeUInt32LE(v >>> 0);
    return b;
  };
  const u16le = (v) => {
    const b = Buffer.alloc(2);
    b.writeUInt16LE(v & 0xffff);
    return b;
  };

  // Build Snappy-compressed .ldb
  const entries = [
    [Buffer.from('_https://evil.example\x00\x01genshin-collected', 'utf8'), 999n, 1, lsLatin1('{"999999":1}')],
    [tgKey('other-key'), 500n, 1, lsLatin1('{"888888":1}')],
    [tgKey('genshin-collected'), 10n, 1, lsLatin1('{"101":1700000000000}')]
  ];
  const dParts = [];
  for (const [ukey, seq, vtype, val] of entries) {
    const ikey = Buffer.concat([ukey, u64le((seq << 8n) | BigInt(vtype))]);
    dParts.push(Buffer.from(encVarint(0)));
    dParts.push(Buffer.from(encVarint(ikey.length)));
    dParts.push(Buffer.from(encVarint(val.length)));
    dParts.push(ikey, val);
  }
  dParts.push(u32le(0));
  const dblock = Buffer.concat(dParts);
  const sParts = [Buffer.from(encVarint(dblock.length))];
  for (let p = 0; p < dblock.length; p += 60) {
    const slice = dblock.subarray(p, Math.min(p + 60, dblock.length));
    sParts.push(Buffer.from([(slice.length - 1) << 2]), slice);
  }
  const sPayload = Buffer.concat(sParts);
  const handle = Buffer.concat([Buffer.from(encVarint(0)), Buffer.from(encVarint(sPayload.length))]);
  const idxBlock = Buffer.concat([
    Buffer.from(encVarint(0)),
    Buffer.from(encVarint(1)),
    Buffer.from(encVarint(handle.length)),
    Buffer.from('z'),
    handle,
    u32le(0)
  ]);
  const idxOff = sPayload.length + 5;
  const footer = Buffer.alloc(48);
  Buffer.concat([
    Buffer.from(encVarint(0)),
    Buffer.from(encVarint(0)),
    Buffer.from(encVarint(idxOff)),
    Buffer.from(encVarint(idxBlock.length))
  ]).copy(footer, 0);
  footer.writeUInt32LE(0x8b80fb57 >>> 0, 40);
  footer.writeUInt32LE(0xdb477524 >>> 0, 44);
  const ldbBytes = Buffer.concat([sPayload, Buffer.from([1]), u32le(0), idxBlock, Buffer.from([0]), u32le(0), footer]);

  // 2. Build newer WAL .log with UTF-16LE JSON
  const makeLog = (seq, vtype, key, val) => {
    const parts = [u64le(seq), u32le(1), Buffer.from([vtype]), Buffer.from(encVarint(key.length)), key];
    if (vtype === 1) parts.push(Buffer.from(encVarint(val.length)), val);
    const batch = Buffer.concat(parts);
    return Buffer.concat([u32le(0), u16le(batch.length), Buffer.from([1]), batch]);
  };
  const logBytes = makeLog(20n, 1, tgKey('genshin-collected'), lsUtf16('{"101":1700000000001,"202":1700000000002,"bad":1,"0":1}'));

  const res = reader.extractFromLevelDbBuffers([
    { name: '000005.ldb', bytes: new Uint8Array(ldbBytes) },
    { name: '000006.log', bytes: new Uint8Array(logBytes) }
  ]);
  assert.strictEqual(res.ok, true);
  assert.deepStrictEqual(res.ids, [101, 202]);

  // 3. Tombstone at higher sequence deletes entry
  const delBytes = makeLog(30n, 0, tgKey('genshin-collected'), Buffer.alloc(0));
  const delRes = reader.extractFromLevelDbBuffers([
    { name: '000005.ldb', bytes: new Uint8Array(ldbBytes) },
    { name: '000006.log', bytes: new Uint8Array(logBytes) },
    { name: '000007.log', bytes: new Uint8Array(delBytes) }
  ]);
  assert.strictEqual(delRes.ok, false);
  assert.strictEqual(delRes.errorCode, 'no_travel_guide_data');
}

async function main() {
  await runImporterTests();
  console.log('  [OK] extension/importer.js Travel Guide backup parsing & UX states passed (9/9)');
  await runBackgroundFilterIdsTests();
  console.log('  [OK] extension/background.js READ_APPSAMPLE_TAB filterIds preservation & parity passed (4/4)');
  runTravelGuideReaderTests();
  console.log('  [OK] extension/travel_guide_reader.js LevelDB .ldb/.log/Snappy/origin/tombstone passed (3/3)');
  console.log('ALL TRAVEL GUIDE IMPORT UNIT TESTS PASSED!');
}

main().catch((err) => {
  console.error('[FAIL]', err && err.stack ? err.stack : err);
  process.exit(1);
});
