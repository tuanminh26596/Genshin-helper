/*
 * Pure-JS read-only Overwolf Travel Guide LocalStorage LevelDB reader.
 * Zero external dependencies. Runs 100% locally in memory inside the browser.
 *
 * Reads ONLY the `genshin-collected` key from the exact Overwolf Travel Guide
 * extension origin (`overwolf-extension://odlnhhbjjgfmdpcnighjmhgeekgmcdneppoaohim`).
 * All other origins, cookies, and LocalStorage keys are ignored.
 */
(function (root) {
  'use strict';

  const TRAVEL_GUIDE_ORIGIN_PREFIX = new TextEncoder().encode(
    '_overwolf-extension://odlnhhbjjgfmdpcnighjmhgeekgmcdneppoaohim\x00'
  );
  const TRAVEL_GUIDE_TARGET_KEY = 'genshin-collected';

  const LDB_FOOTER_LEN = 48;
  const LDB_MAGIC_LO = 0x8B80FB57 >>> 0;
  const LDB_MAGIC_HI = 0xDB477524 >>> 0;
  const LOG_BLOCK_SIZE = 32768;
  const LOG_HEADER_SIZE = 7;

  const MAX_FILE_BYTES = 64 * 1024 * 1024;
  const MAX_DECOMPRESSED_BLOCK_BYTES = 16 * 1024 * 1024;
  const MAX_COLLECTED_IDS = 200000;
  const MAX_WRITE_BATCH_ENTRIES = 100000;
  const MAX_RESTARTS = 1000000;

  function readU32LE(bytes, offset) {
    return (
      (bytes[offset]) |
      (bytes[offset + 1] << 8) |
      (bytes[offset + 2] << 16) |
      (bytes[offset + 3] << 24)
    ) >>> 0;
  }

  function readU16LE(bytes, offset) {
    return (bytes[offset] | (bytes[offset + 1] << 8)) & 0xFFFF;
  }

  function readU64LEBigInt(bytes, offset) {
    const lo = BigInt(readU32LE(bytes, offset));
    const hi = BigInt(readU32LE(bytes, offset + 4));
    return (hi << 32n) | lo;
  }

  function readVarint(bytes, state) {
    let val = 0;
    let shift = 0;
    while (state.pos < bytes.length && shift < 49) {
      const b = bytes[state.pos++];
      val += (b & 0x7F) * Math.pow(2, shift);
      if ((b & 0x80) === 0) return val;
      shift += 7;
    }
    return null;
  }

  function snappyDecompress(data) {
    const state = { pos: 0 };
    const uncompLen = readVarint(data, state);
    if (uncompLen === null || uncompLen < 0 || uncompLen > MAX_DECOMPRESSED_BLOCK_BYTES) {
      return null;
    }
    const out = new Uint8Array(uncompLen);
    let outPos = 0;
    let i = state.pos;

    while (i < data.length) {
      const tag = data[i++];
      const kind = tag & 3;
      if (kind === 0) {
        let len = (tag >> 2) + 1;
        if (len > 60) {
          const extra = len - 60;
          if (extra > 4 || i + extra > data.length) return null;
          let extLen = 0;
          for (let j = 0; j < extra; j++) {
            extLen += data[i + j] * Math.pow(256, j);
          }
          i += extra;
          len = extLen + 1;
        }
        if (i + len > data.length || outPos + len > uncompLen) return null;
        out.set(data.subarray(i, i + len), outPos);
        i += len;
        outPos += len;
      } else if (kind === 1) {
        const len = ((tag >> 2) & 7) + 4;
        if (i >= data.length) return null;
        const offset = ((tag >> 5) << 8) | data[i++];
        if (offset === 0 || offset > outPos || outPos + len > uncompLen) return null;
        for (let k = 0; k < len; k++) {
          out[outPos] = out[outPos - offset];
          outPos++;
        }
      } else if (kind === 2) {
        const len = (tag >> 2) + 1;
        if (i + 2 > data.length) return null;
        const offset = readU16LE(data, i);
        i += 2;
        if (offset === 0 || offset > outPos || outPos + len > uncompLen) return null;
        for (let k = 0; k < len; k++) {
          out[outPos] = out[outPos - offset];
          outPos++;
        }
      } else {
        const len = (tag >> 2) + 1;
        if (i + 4 > data.length) return null;
        const offset = readU32LE(data, i);
        i += 4;
        if (offset === 0 || offset > outPos || outPos + len > uncompLen) return null;
        for (let k = 0; k < len; k++) {
          out[outPos] = out[outPos - offset];
          outPos++;
        }
      }
    }
    return outPos === uncompLen ? out : out.subarray(0, outPos);
  }

  function decodeLsString(bytes) {
    if (!bytes || bytes.length === 0) return '';
    const prefix = bytes[0];
    const body = bytes.subarray(1);
    if (prefix === 1) {
      let s = '';
      for (let i = 0; i < body.length; i += 8192) {
        s += String.fromCharCode.apply(null, body.subarray(i, i + 8192));
      }
      return s;
    }
    if (prefix === 0) {
      const len = body.length - (body.length % 2);
      return new TextDecoder('utf-16le').decode(body.subarray(0, len));
    }
    return new TextDecoder('utf-8').decode(bytes);
  }

  function hasOriginPrefix(userKey) {
    if (userKey.length < TRAVEL_GUIDE_ORIGIN_PREFIX.length) return false;
    for (let i = 0; i < TRAVEL_GUIDE_ORIGIN_PREFIX.length; i++) {
      if (userKey[i] !== TRAVEL_GUIDE_ORIGIN_PREFIX[i]) return false;
    }
    return true;
  }

  function considerEntry(userKey, seqBig, vtype, val, latestRef) {
    if (!hasOriginPrefix(userKey)) return;
    const keySuffix = userKey.subarray(TRAVEL_GUIDE_ORIGIN_PREFIX.length);
    if (decodeLsString(keySuffix) !== TRAVEL_GUIDE_TARGET_KEY) return;
    if (!latestRef.entry || seqBig >= latestRef.entry.seq) {
      latestRef.entry = {
        seq: seqBig,
        vtype,
        val: val.slice()
      };
    }
  }

  function readLdbBlock(fileBytes, offset, size) {
    const trailerEnd = offset + size + 5;
    if (offset < 0 || size < 0 || trailerEnd > fileBytes.length) return null;
    const payload = fileBytes.subarray(offset, offset + size);
    const ctype = fileBytes[offset + size];
    if (ctype === 0) {
      return payload.length <= MAX_DECOMPRESSED_BLOCK_BYTES ? payload : null;
    }
    if (ctype === 1) {
      return snappyDecompress(payload);
    }
    return null;
  }

  function parseLdbBlockEntries(block, onEntry) {
    if (!block || block.length < 4) return;
    const numRestarts = readU32LE(block, block.length - 4);
    if (numRestarts > MAX_RESTARTS) return;
    const end = block.length - 4 - numRestarts * 4;
    if (end < 0) return;

    const state = { pos: 0 };
    let prevKey = new Uint8Array(0);
    while (state.pos < end) {
      const shared = readVarint(block, state);
      const unshared = readVarint(block, state);
      const valLen = readVarint(block, state);
      if (
        shared === null ||
        unshared === null ||
        valLen === null ||
        shared > prevKey.length
      ) {
        return;
      }
      const keyEnd = state.pos + unshared;
      const valEnd = keyEnd + valLen;
      if (valEnd > end) return;

      const key = new Uint8Array(shared + unshared);
      key.set(prevKey.subarray(0, shared), 0);
      key.set(block.subarray(state.pos, keyEnd), shared);
      const val = block.subarray(keyEnd, valEnd);
      state.pos = valEnd;
      onEntry(key, val);
      prevKey = key;
    }
  }

  function scanLdbBytes(fileBytes, latestRef) {
    if (fileBytes.length < LDB_FOOTER_LEN) return;
    const footerStart = fileBytes.length - LDB_FOOTER_LEN;
    const magicLo = readU32LE(fileBytes, footerStart + 40);
    const magicHi = readU32LE(fileBytes, footerStart + 44);
    if (magicLo !== LDB_MAGIC_LO || magicHi !== LDB_MAGIC_HI) return;

    const fState = { pos: footerStart };
    if (readVarint(fileBytes, fState) === null) return; // meta_off
    if (readVarint(fileBytes, fState) === null) return; // meta_sz
    const idxOff = readVarint(fileBytes, fState);
    const idxSz = readVarint(fileBytes, fState);
    if (idxOff === null || idxSz === null) return;

    const idxBlock = readLdbBlock(fileBytes, idxOff, idxSz);
    if (!idxBlock) return;

    parseLdbBlockEntries(idxBlock, (_ikey, handle) => {
      const hState = { pos: 0 };
      const boff = readVarint(handle, hState);
      const bsz = readVarint(handle, hState);
      if (boff === null || bsz === null) return;
      const dblock = readLdbBlock(fileBytes, boff, bsz);
      if (!dblock) return;
      parseLdbBlockEntries(dblock, (ikey, val) => {
        if (ikey.length < 8) return;
        const tag = readU64LEBigInt(ikey, ikey.length - 8);
        const seq = tag >> 8n;
        const vtype = Number(tag & 0xFFn);
        considerEntry(ikey.subarray(0, ikey.length - 8), seq, vtype, val, latestRef);
      });
    });
  }

  function concatChunks(chunks, totalLen) {
    const out = new Uint8Array(totalLen);
    let pos = 0;
    for (const c of chunks) {
      out.set(c, pos);
      pos += c.length;
    }
    return out;
  }

  function parseWriteBatch(payload, latestRef) {
    if (!payload || payload.length < 12) return;
    const baseSeq = readU64LEBigInt(payload, 0);
    const count = readU32LE(payload, 8);
    if (count > MAX_WRITE_BATCH_ENTRIES) return;

    const state = { pos: 12 };
    for (let idx = 0; idx < count; idx++) {
      if (state.pos >= payload.length) break;
      const vtype = payload[state.pos++];
      const klen = readVarint(payload, state);
      if (klen === null || state.pos + klen > payload.length) break;
      const ukey = payload.subarray(state.pos, state.pos + klen);
      state.pos += klen;

      let val = new Uint8Array(0);
      if (vtype === 1) {
        const vlen = readVarint(payload, state);
        if (vlen === null || state.pos + vlen > payload.length) break;
        val = payload.subarray(state.pos, state.pos + vlen);
        state.pos += vlen;
      }
      considerEntry(ukey, baseSeq + BigInt(idx), vtype, val, latestRef);
    }
  }

  function scanLogBytes(data, latestRef) {
    let pos = 0;
    let fragChunks = [];
    let fragLen = 0;

    while (pos < data.length) {
      const rem = LOG_BLOCK_SIZE - (pos % LOG_BLOCK_SIZE);
      if (rem < LOG_HEADER_SIZE) {
        pos += rem;
        continue;
      }
      if (pos + LOG_HEADER_SIZE > data.length) break;
      const length = readU16LE(data, pos + 4);
      const rtype = data[pos + 6];
      pos += LOG_HEADER_SIZE;
      if (pos + length > data.length) break;
      const chunk = data.subarray(pos, pos + length);
      pos += length;

      let payload = null;
      if (rtype === 1) {
        fragChunks = [];
        fragLen = 0;
        payload = chunk;
      } else if (rtype === 2) {
        if (chunk.length > MAX_DECOMPRESSED_BLOCK_BYTES) break;
        fragChunks = [chunk];
        fragLen = chunk.length;
        continue;
      } else if (rtype === 3) {
        if (fragLen + chunk.length > MAX_DECOMPRESSED_BLOCK_BYTES) {
          fragChunks = [];
          fragLen = 0;
          break;
        }
        fragChunks.push(chunk);
        fragLen += chunk.length;
        continue;
      } else if (rtype === 4) {
        if (fragLen + chunk.length > MAX_DECOMPRESSED_BLOCK_BYTES) {
          fragChunks = [];
          fragLen = 0;
          break;
        }
        fragChunks.push(chunk);
        fragLen += chunk.length;
        payload = concatChunks(fragChunks, fragLen);
        fragChunks = [];
        fragLen = 0;
      } else {
        fragChunks = [];
        fragLen = 0;
        continue;
      }

      parseWriteBatch(payload, latestRef);
    }
  }

  function parseCollectedIdsFromJsonText(jsonText) {
    const parsed = JSON.parse(jsonText);
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      return { ok: false, errorCode: 'invalid_data' };
    }
    const ids = new Set();
    let totalEntries = 0;
    for (const [k, v] of Object.entries(parsed)) {
      if (!/^\d+$/.test(k)) continue;
      if (typeof v !== 'number' || !Number.isFinite(v)) continue;
      const n = Number(k);
      if (!Number.isSafeInteger(n) || n <= 0) continue;
      totalEntries++;
      if (totalEntries > MAX_COLLECTED_IDS) {
        return { ok: false, errorCode: 'invalid_data' };
      }
      ids.add(n);
    }
    return { ok: true, ids: Array.from(ids).sort((a, b) => a - b) };
  }

  /**
   * Extracts Travel Guide's `genshin-collected` marker IDs from an array of
   * `{ name: string, bytes: Uint8Array }` representing LevelDB `.ldb` and `.log` files.
   */
  function extractFromLevelDbBuffers(fileEntries) {
    const sorted = fileEntries
      .filter((f) => f && f.name && f.bytes instanceof Uint8Array)
      .filter((f) => {
        const lower = String(f.name).toLowerCase();
        return (lower.endsWith('.ldb') || lower.endsWith('.log')) && f.bytes.length <= MAX_FILE_BYTES;
      })
      .sort((a, b) => String(a.name).toLowerCase().localeCompare(String(b.name).toLowerCase()));

    const latestRef = { entry: null };
    for (const file of sorted) {
      const lower = String(file.name).toLowerCase();
      if (lower.endsWith('.ldb')) {
        scanLdbBytes(file.bytes, latestRef);
      } else if (lower.endsWith('.log')) {
        scanLogBytes(file.bytes, latestRef);
      }
    }

    if (!latestRef.entry || latestRef.entry.vtype !== 1) {
      return { ok: false, errorCode: 'no_travel_guide_data' };
    }

    try {
      const jsonText = decodeLsString(latestRef.entry.val);
      const parsed = parseCollectedIdsFromJsonText(jsonText);
      if (!parsed.ok) return parsed;
      if (parsed.ids.length === 0) {
        return { ok: false, errorCode: 'empty_collected' };
      }
      return { ok: true, ids: parsed.ids };
    } catch (_err) {
      return { ok: false, errorCode: 'invalid_data' };
    }
  }

  const api = {
    extractFromLevelDbBuffers,
    snappyDecompress
  };

  if (typeof module !== 'undefined' && module.exports) {
    module.exports = api;
  }
  if (root) {
    root.GHTravelGuideReader = api;
  }
})(typeof globalThis !== 'undefined' ? globalThis : this);
