'use strict';

// Firefox background pages do not have importScripts. The manifest loads
// providers_registry.js before background.js there; Chromium's service worker
// still needs importScripts.
if (typeof importScripts === 'function') {
  importScripts('providers_registry.js');
}

// Firefox exposes promise-based APIs under `browser`; Chromium MV3 returns
// promises from `chrome.*` when no callback is supplied. Use the promise-based
// object for the async/await call sites below so one background file works in
// both browsers.
const EXT = (typeof browser !== 'undefined' && browser && browser.tabs) ? browser : chrome;

const API_BASE = 'http://127.0.0.1:8765';
const ALARM_NAME = 'gh-keepalive-poll';
const MAP_DEFAULT_URL = GHMapProviders.getProvider('hoyolab').defaultUrl;
const NATIVE_HOST_NAME = 'com.genshinhelper.host';

const MAP_TAB_ALLOWED_ROUTES = Object.freeze({
  '/status': Object.freeze(['GET']),
  '/route': Object.freeze(['GET', 'POST']),
  '/action_feedback': Object.freeze(['POST']),
  '/tab_visibility': Object.freeze(['POST']),
  '/report_state': Object.freeze(['POST']),
  '/nearby_pins': Object.freeze(['POST']),
  '/lan_pins': Object.freeze(['POST']),
  '/nav_command': Object.freeze(['POST']),
  '/plan_tsp_route': Object.freeze(['POST']),
  '/cross_map_export': Object.freeze(['POST']),
  '/calibrate_provider': Object.freeze(['POST']),
  '/save_diagnostic_note': Object.freeze(['POST']),
  '/open_diagnostics': Object.freeze(['POST'])
});

const MAP_TAB_ALLOWED_ROUTE_ACTIONS = new Set([
  'load',
  'clear',
  'reset',
  'reset_section',
  'sync_marked',
  'export',
  'status',
  'section_prev',
  'section_next',
  'step_prev',
  'step_next',
  'set_section',
  'set_sections_enabled',
  'section',
  'mark_stop',
  'unmark_stop',
  'parse_share_url'
]);

const MAP_TAB_FORWARDED_EVENTS = new Set([
  'GH_CMD_EXPORT_PINS',
  'GH_CMD_IMPORT_PINS',
  'GH_CMD_FOCUS_PIN',
  'GH_CMD_PLAN_TSP',
  'GH_CMD_CLEAR_TSP',
  'GH_CMD_REFRESH_PINS',
  'GH_CMD_ROUTE_EXPORT',
  'GH_CMD_ROUTE_IMPORT',
  'GH_CMD_ROUTE_CLEAR',
  'HOTKEY_UPDATED',
  'LANGUAGE_UPDATED',
  'AUTO_SYNC_UPDATED',
  'SINGLE_MONITOR_UPDATED',
  'ENGINE_STATE_UPDATED',
  'DIAGNOSTIC_CAPTURED',
  'ROUTE_UPDATED',
  'TARGET_LOCK_UPDATED',
  'NAV_TARGET_UPDATED',
  'TSP_ROUTE_UPDATED',
  'MINIMAP_POSITION',
  'LIVE_POSITION',
  'NAV_MARK_PIN',
  'LAN_FOCUS_PIN',
  'LAN_SET_FLOOR',
  'MANUAL_FLOOR_LOCK_UPDATED',
  'SYNC_POSITION_ONLY'
]);

const IS_FIREFOX_EXT = (() => {
  try {
    return (
      typeof chrome !== 'undefined' &&
      chrome.runtime &&
      typeof chrome.runtime.getURL === 'function' &&
      chrome.runtime.getURL('').startsWith('moz-extension:')
    );
  } catch (_) {
    return false;
  }
})();

const BROWSER_INSTANCE_ID = (() => {
  try {
    const bytes = new Uint8Array(6);
    crypto.getRandomValues(bytes);
    return `bi_${Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('')}`;
  } catch (_) {
    return `bi_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 8)}`;
  }
})();

function getAuthoritativeTabId(tabId) {
  return typeof tabId === 'number' ? `${BROWSER_INSTANCE_ID}:${tabId}` : null;
}

function inferRouteActionFromPayload(body, normMethod) {
  if (normMethod === 'GET') return 'status';
  if (!body || typeof body !== 'object' || Array.isArray(body)) return 'status';
  const raw = typeof body.action === 'string' ? body.action.trim().toLowerCase() : '';
  if (raw) return raw;
  if (body.sections || body.data || body.format || body.raw || body.document) return 'load';
  return 'status';
}

function isAllowedMapTabApiRequest(path, method, body) {
  if (typeof path !== 'string' || !path.startsWith('/')) return false;
  if (/[?#\\\s]/.test(path) || path.includes('..')) return false;
  if (!Object.prototype.hasOwnProperty.call(MAP_TAB_ALLOWED_ROUTES, path)) return false;
  const normMethod = String(method || 'GET').toUpperCase();
  if (!MAP_TAB_ALLOWED_ROUTES[path].includes(normMethod)) return false;
  if (path === '/route' && normMethod === 'POST') {
    const action = inferRouteActionFromPayload(body, normMethod);
    if (!MAP_TAB_ALLOWED_ROUTE_ACTIONS.has(action)) return false;
  }
  return true;
}

function isTrustedExtensionPageSender(sender) {
  if (!sender || typeof sender !== 'object') return false;
  if (sender.id && typeof chrome !== 'undefined' && chrome.runtime && chrome.runtime.id && sender.id !== chrome.runtime.id) {
    return false;
  }
  const extBase = (typeof chrome !== 'undefined' && chrome.runtime && typeof chrome.runtime.getURL === 'function')
    ? chrome.runtime.getURL('')
    : '';
  if (!extBase) return false;
  const url = typeof sender.url === 'string' ? sender.url : '';
  if (url.startsWith(extBase)) return true;
  const tabUrl = sender.tab && typeof sender.tab.url === 'string' ? sender.tab.url : '';
  return !url && tabUrl.startsWith(extBase);
}

const PAIMON_IMPORT_URL = 'https://paimon.moe/wish/import';
const PAIMON_ALLOWED_PATHS = new Set(['/wish', '/wish/import', '/timeline', '/achievement']);

function isTrustedPaimonImportSender(sender) {
  if (!sender || typeof sender !== 'object') return false;
  if (sender.id && typeof chrome !== 'undefined' && chrome.runtime && chrome.runtime.id && sender.id !== chrome.runtime.id) {
    return false;
  }
  if (sender.frameId !== 0) return false;
  const tab = sender.tab;
  if (!tab || typeof tab.id !== 'number') return false;
  const rawUrl = (typeof sender.url === 'string' && sender.url) || (typeof tab.url === 'string' ? tab.url : '');
  if (!rawUrl) return false;
  try {
    const parsed = new URL(rawUrl);
    return parsed.protocol === 'https:' && parsed.hostname === 'paimon.moe' && parsed.pathname.startsWith('/wish/import');
  } catch (_) {
    return false;
  }
}

function isPaimonImportUrl(rawUrl) {
  if (typeof rawUrl !== 'string' || !rawUrl) return false;
  try {
    const parsed = new URL(rawUrl);
    return parsed.protocol === 'https:' && parsed.hostname === 'paimon.moe' && parsed.pathname.startsWith('/wish/import');
  } catch (_) {
    return false;
  }
}

function waitForTabComplete(tabId, timeoutMs = 15000) {
  return new Promise((resolve) => {
    let settled = false;
    let timer = null;
    const done = (tabObj) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      try {
        chrome.tabs.onUpdated.removeListener(onUpdated);
      } catch (_) {}
      resolve(tabObj || null);
    };
    const onUpdated = (id, changeInfo, tabObj) => {
      if (id !== tabId) return;
      if (changeInfo && changeInfo.status === 'complete' && tabObj && isPaimonImportUrl(tabObj.url)) {
        done(tabObj);
      }
    };
    try {
      chrome.tabs.onUpdated.addListener(onUpdated);
    } catch (_) {}
    timer = setTimeout(() => {
      chrome.tabs.get(tabId, (tabObj) => {
        void (chrome.runtime && chrome.runtime.lastError);
        done(tabObj || null);
      });
    }, timeoutMs);
    chrome.tabs.get(tabId, (tabObj) => {
      const err = chrome.runtime && chrome.runtime.lastError;
      if (!err && tabObj && tabObj.status === 'complete' && isPaimonImportUrl(tabObj.url)) {
        done(tabObj);
      }
    });
  });
}

async function findOrOpenPaimonTab(targetUrl, preferredTabId = null) {
  let targetTab = null;
  if (typeof preferredTabId === 'number') {
    targetTab = await new Promise((res) => {
      chrome.tabs.get(preferredTabId, (t) => {
        const err = chrome.runtime && chrome.runtime.lastError;
        res(!err && t ? t : null);
      });
    });
    if (targetTab && typeof targetTab.url === 'string') {
      try {
        const u = new URL(targetTab.url);
        if (u.protocol !== 'https:' || u.hostname !== 'paimon.moe') {
          targetTab = null;
        }
      } catch (_) {
        targetTab = null;
      }
    } else {
      targetTab = null;
    }
  }

  if (!targetTab) {
    const tabs = await new Promise((res) => {
      chrome.tabs.query({ url: 'https://paimon.moe/*' }, (list) => {
        void (chrome.runtime && chrome.runtime.lastError);
        res(Array.isArray(list) ? list : []);
      });
    });
    targetTab =
      tabs.find((t) => t && t.active && isPaimonImportUrl(t.url)) ||
      tabs.find((t) => t && isPaimonImportUrl(t.url)) ||
      tabs.find((t) => t && t.active) ||
      tabs[0] ||
      null;
  }

  if (targetTab && typeof targetTab.id === 'number') {
    const alreadyExact = (() => {
      try {
        const cur = new URL(targetTab.url || '');
        const want = new URL(targetUrl);
        return cur.origin === want.origin && cur.pathname === want.pathname;
      } catch (_) {
        return false;
      }
    })();
    if (typeof targetTab.windowId === 'number') {
      await new Promise((res) => {
        chrome.windows.update(targetTab.windowId, { focused: true }, () => {
          void (chrome.runtime && chrome.runtime.lastError);
          res();
        });
      });
    }
    const updated = await new Promise((res) => {
      const props = alreadyExact ? { active: true } : { url: targetUrl, active: true };
      chrome.tabs.update(targetTab.id, props, (t) => {
        void (chrome.runtime && chrome.runtime.lastError);
        res(t || targetTab);
      });
    });
    return updated;
  }

  return await new Promise((res) => {
    chrome.tabs.create({ url: targetUrl, active: true }, (created) => {
      void (chrome.runtime && chrome.runtime.lastError);
      res(created || null);
    });
  });
}

// Executed strictly inside top-frame ISOLATED world of https://paimon.moe/wish/import.
async function automatePaimonImportOnPage(wishUrl, targetServer, autoSave, expectedOrigin = 'https://paimon.moe') {
  const isSafeImportLocation = () => (
    window.location.origin === expectedOrigin &&
    window.location.pathname.startsWith('/wish/import')
  );
  if (!isSafeImportLocation()) {
    wishUrl = '';
    return { ok: false, error_code: 'unexpected_tab_url' };
  }

  const sleepLocal = (ms) => new Promise((r) => setTimeout(r, ms));
  const rootScope = () => document.querySelector('div.max-w-screen-lg') || document;

  const waitUntil = async (fn, timeoutMs = 8000, stepMs = 80) => {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const val = fn();
      if (val) return val;
      await sleepLocal(stepMs);
    }
    return fn();
  };

  // Wait for Svelte hydration.
  const hydrated = await waitUntil(
    () => rootScope().querySelector('.content button.h-14') || rootScope().querySelector('.content button.pill'),
    8000,
    80
  );
  if (!hydrated) {
    return { ok: false, error_code: 'page_not_ready' };
  }

  // Ensure Platform = PC and Method = Auto Importer (Method 1) so text input is mounted.
  const allPills = Array.from(rootScope().querySelectorAll('.content button.pill'));
  const pcPill = allPills.find((b) => (b.textContent || '').trim().toUpperCase() === 'PC');
  if (pcPill && !pcPill.classList.contains('active') && !pcPill.disabled) {
    pcPill.click();
    await sleepLocal(90);
  }
  const pillGroups = Array.from(rootScope().querySelectorAll('.content')).filter((c) => c.querySelector('button.pill'));
  if (pillGroups.length >= 2) {
    const methodPills = Array.from(pillGroups[1].querySelectorAll('button.pill'));
    if (methodPills.length > 0 && !methodPills[0].classList.contains('active') && !methodPills[0].disabled) {
      methodPills[0].click();
      await sleepLocal(90);
    }
  }

  // Step 1: Select matching server if needed.
  const normWant = String(targetServer || 'Asia').trim().toLowerCase();
  const selectBtn = rootScope().querySelector('.content button.h-14');
  if (selectBtn && !selectBtn.disabled) {
    const curLabel = (selectBtn.textContent || '').trim().toLowerCase();
    const alreadyMatches = curLabel.includes(normWant);
    if (!alreadyMatches) {
      selectBtn.click();
      await sleepLocal(60);
      const selectContainer = selectBtn.parentElement;
      const optionEl = await waitUntil(() => {
        if (!selectContainer) return null;
        const opts = Array.from(selectContainer.querySelectorAll('span.cursor-pointer'));
        return opts.find((el) => (el.textContent || '').trim().toLowerCase().includes(normWant)) || null;
      }, 600, 40);
      if (optionEl) {
        optionEl.click();
        await sleepLocal(110);
      }
    }
  }

  // Locate URL input.
  const urlInput = await waitUntil(
    () =>
      rootScope().querySelector('.content input[type="text"]') ||
      rootScope().querySelector('input[placeholder*="http"]'),
    2500,
    60
  );
  if (!urlInput) {
    return { ok: false, error_code: 'input_not_found' };
  }
  if (!isSafeImportLocation()) {
    wishUrl = '';
    return { ok: false, error_code: 'unexpected_tab_url' };
  }

  // Fill URL via native prototype setter and notify Svelte binding.
  const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')?.set;
  if (setter) setter.call(urlInput, wishUrl);
  else urlInput.value = wishUrl;
  wishUrl = '';
  urlInput.dispatchEvent(new Event('input', { bubbles: true }));
  urlInput.dispatchEvent(new Event('change', { bubbles: true }));
  await sleepLocal(60);

  // Locate Import button structurally (works across every Paimon.moe locale).
  const inputBlock = urlInput.closest('.content') || rootScope();
  const importBtn =
    inputBlock.querySelector('button.text-green-400.rounded-l-xl') ||
    inputBlock.querySelector('button.text-green-400') ||
    rootScope().querySelector('button.text-green-400.rounded-l-xl');
  if (!importBtn || importBtn.disabled) {
    return { ok: false, error_code: 'import_btn_not_found' };
  }

  importBtn.click();
  if (typeof inputBlock.scrollIntoView === 'function') {
    inputBlock.scrollIntoView({ behavior: 'smooth', block: 'center' });
  }
  if (typeof window.__ghPaimonUpdateStatus === 'function') {
    window.__ghPaimonUpdateStatus({ phase: 'importing' });
  }

  // Start clean completion / auto-save watcher in isolated world.
  if (window.__ghPaimonWatcherTimer) {
    clearInterval(window.__ghPaimonWatcherTimer);
    window.__ghPaimonWatcherTimer = null;
  }
  const watchToken = (window.__ghPaimonWatcherToken = (window.__ghPaimonWatcherToken || 0) + 1);
  let ticks = 0;
  const maxTicks = 450; // 180 seconds max

  window.__ghPaimonWatcherTimer = setInterval(() => {
    if (window.__ghPaimonWatcherToken !== watchToken || !window.location.pathname.startsWith('/wish/import')) {
      clearInterval(window.__ghPaimonWatcherTimer);
      window.__ghPaimonWatcherTimer = null;
      return;
    }
    ticks += 1;
    if (ticks > maxTicks) {
      clearInterval(window.__ghPaimonWatcherTimer);
      window.__ghPaimonWatcherTimer = null;
      return;
    }

    const scope = rootScope();
    const errBox = scope.querySelector('.content div.bg-red-400, div.bg-red-400');
    if (errBox && (errBox.textContent || '').trim()) {
      clearInterval(window.__ghPaimonWatcherTimer);
      window.__ghPaimonWatcherTimer = null;
      if (typeof window.__ghPaimonUpdateStatus === 'function') {
        window.__ghPaimonUpdateStatus({ phase: 'error', text: errBox.textContent.trim() });
      }
      return;
    }

    const saveBtn = scope.querySelector('button.text-green-400:not(.rounded-l-xl)');
    if (saveBtn && !saveBtn.disabled) {
      clearInterval(window.__ghPaimonWatcherTimer);
      window.__ghPaimonWatcherTimer = null;
      if (typeof saveBtn.scrollIntoView === 'function') {
        saveBtn.scrollIntoView({ behavior: 'smooth', block: 'center' });
      }
      if (autoSave) {
        saveBtn.click();
        if (typeof window.__ghPaimonUpdateStatus === 'function') {
          window.__ghPaimonUpdateStatus({ phase: 'saved' });
        }
      } else if (typeof window.__ghPaimonUpdateStatus === 'function') {
        window.__ghPaimonUpdateStatus({ phase: 'ready_to_save' });
      }
      return;
    }

    const importStillPresent = Boolean(scope.querySelector('button.text-green-400.rounded-l-xl'));
    const hasProgressTable = Boolean(scope.querySelector('table.progress'));
    const hasSpinningIcon = Boolean(scope.querySelector('.step-number svg g[style*="animation"]'));
    if (!importStillPresent && !hasProgressTable && !hasSpinningIcon && ticks > 2) {
      clearInterval(window.__ghPaimonWatcherTimer);
      window.__ghPaimonWatcherTimer = null;
      if (typeof window.__ghPaimonUpdateStatus === 'function') {
        window.__ghPaimonUpdateStatus({ phase: 'no_new_data' });
      }
    }
  }, 400);

  return { ok: true, stage: 'importing', paimon_server: targetServer, auto_save: Boolean(autoSave) };
}

function getConnectedProvidersSummary() {
  const providerCounts = {};
  let activeProvider = null;
  for (const port of ports) {
    const tab = port && port.sender && port.sender.tab;
    const pid = (tab && tab.url) ? (GHMapProviders.detectProviderFromUrl(tab.url) || 'hoyolab') : 'hoyolab';
    providerCounts[pid] = (providerCounts[pid] || 0) + 1;
    if (tab && typeof tab.id === 'number' && tab.id === primaryMapTabId) {
      activeProvider = pid;
    }
  }
  if (!activeProvider) {
    const keys = Object.keys(providerCounts);
    if (keys.length > 0) activeProvider = keys[0];
  }
  return { activeProvider, providerCounts };
}

const ports = new Set();
let primaryMapTabId = null;
let focusedWindowId = null;
let lastEventSeq = -1;
let connected = false;
let engineActive = true;
let lastStatus = null;
let lastSync = null;
let lastUpdateState = null;
let postUpdateReconnectTimer = null;
let postUpdateReconnectUntil = 0;
let pollInFlight = false;
let pollTimer = null;
let pollAbortController = null;
let pollGeneration = 0;
let cachedI18nBundles = null;
let firefoxAuthToken = null;
let firefoxTokenInflight = null;
let pendingRouteDrawerHint = null;
const ROUTE_DRAWER_HINT_TTL_MS = 20000;

function focusMapTabForPort(preferredProvider = null) {
  const allPorts = Array.from(ports).filter(
    (p) => p && p.sender && p.sender.tab && typeof p.sender.tab.id === 'number'
  );
  if (allPorts.length === 0) return Promise.resolve(null);
  let chosen = null;
  if (preferredProvider) {
    chosen = allPorts.find((p) => (
      GHMapProviders.detectProviderFromUrl(p.sender.tab.url || '') === preferredProvider
    )) || null;
  }
  if (!chosen && primaryMapTabId !== null) {
    chosen = allPorts.find((p) => p.sender.tab.id === primaryMapTabId) || null;
  }
  if (!chosen) chosen = allPorts[0];
  const tab = chosen.sender.tab;
  return new Promise((resolve) => {
    const activateTab = () => {
      chrome.tabs.update(tab.id, { active: true }, () => {
        void (chrome.runtime && chrome.runtime.lastError);
        resolve(tab.id);
      });
    };
    if (typeof tab.windowId === 'number') {
      chrome.windows.update(tab.windowId, { focused: true }, () => {
        void (chrome.runtime && chrome.runtime.lastError);
        activateTab();
      });
    } else {
      activateTab();
    }
  });
}

async function loadI18nBundlesInSw() {
  if (
    cachedI18nBundles &&
    ['vi', 'en', 'ja', 'ru'].some((l) => Object.keys(cachedI18nBundles[l] || {}).length > 0)
  ) {
    return cachedI18nBundles;
  }
  const fetchOne = async (rel) => {
    try {
      const res = await fetch(chrome.runtime.getURL(rel));
      if (!res.ok) return {};
      const parsed = await res.json();
      return (parsed && typeof parsed === 'object') ? parsed : {};
    } catch (e) {
      return {};
    }
  };
  const [vi, en, ja, ru] = await Promise.all([
    fetchOne('locales/vi.json'),
    fetchOne('locales/en.json'),
    fetchOne('locales/ja.json'),
    fetchOne('locales/ru.json')
  ]);
  const loaded = { vi, en, ja, ru };
  if (['vi', 'en', 'ja', 'ru'].some((l) => Object.keys(loaded[l] || {}).length > 0)) {
    cachedI18nBundles = loaded;
  }
  return loaded;
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function updateBadge(isConnected, isEngineActive = engineActive) {
  try {
    let text = 'OFF';
    let color = '#dc2626';
    if (isConnected) {
      if (isEngineActive) {
        text = 'ON';
        color = '#16a34a';
      } else {
        text = 'ZZZ';
        color = '#d97706';
      }
    }
    chrome.action.setBadgeText({ text });
    chrome.action.setBadgeBackgroundColor({ color });
    if (typeof chrome.action.setBadgeTextColor === 'function') {
      chrome.action.setBadgeTextColor({ color: '#ffffff' });
    }
  } catch (e) {}
}

function broadcastToTabs(payload) {
  let outPayload = payload;
  let targetPorts = Array.from(ports);

  if (payload && payload.kind === 'SERVER_EVENT') {
    const ev = payload.data;
    const evType = ev && typeof ev.type === 'string' ? ev.type : '';
    if (!evType || !MAP_TAB_FORWARDED_EVENTS.has(evType)) {
      return;
    }

    const { owner_tab_id: ownerTabId, ...safeEv } = ev;
    outPayload = { ...payload, data: safeEv };

    const targetProv =
      typeof ev.target_provider === 'string' && ev.target_provider.trim()
        ? ev.target_provider.trim().toLowerCase()
        : null;

    if (typeof ownerTabId === 'string' && ownerTabId.trim()) {
      const wantOwner = ownerTabId.trim();
      targetPorts = targetPorts.filter((p) => {
        const tid = p && p.sender && p.sender.tab ? p.sender.tab.id : null;
        return getAuthoritativeTabId(tid) === wantOwner;
      });
    } else if (evType === 'DIAGNOSTIC_CAPTURED' || evType.startsWith('GH_CMD_')) {
      const primaryId = resolvePrimaryMapTabId();
      let chosen = null;
      if (targetProv) {
        chosen =
          targetPorts.find((p) => {
            const tab = p && p.sender && p.sender.tab;
            return (
              tab &&
              tab.id === primaryId &&
              GHMapProviders.detectProviderFromUrl(tab.url) === targetProv
            );
          }) ||
          targetPorts.find((p) => {
            const tab = p && p.sender && p.sender.tab;
            return tab && tab.active && GHMapProviders.detectProviderFromUrl(tab.url) === targetProv;
          }) ||
          (targetPorts.length === 1 &&
          GHMapProviders.detectProviderFromUrl(
            targetPorts[0] && targetPorts[0].sender && targetPorts[0].sender.tab && targetPorts[0].sender.tab.url
          ) === targetProv
            ? targetPorts[0]
            : null);
      } else {
        chosen =
          getConnectedPortForTab(primaryId) ||
          targetPorts.find((p) => p && p.sender && p.sender.tab && p.sender.tab.active) ||
          (targetPorts.length === 1 ? targetPorts[0] : null);
      }
      targetPorts = chosen ? [chosen] : [];
    } else if (targetProv) {
      targetPorts = targetPorts.filter((p) => {
        const url = p && p.sender && p.sender.tab && p.sender.tab.url;
        return GHMapProviders.detectProviderFromUrl(url) === targetProv;
      });
    }
  }

  for (const port of targetPorts) {
    try {
      port.postMessage(outPayload);
    } catch (e) {
      ports.delete(port);
    }
  }
}

function setConnectionState(nextConnected) {
  const normalized = Boolean(nextConnected);
  const changed = connected !== normalized;
  connected = normalized;
  updateBadge(connected, engineActive);
  if (changed) {
    broadcastToTabs({ kind: 'CONNECTION_STATUS', connected, engineActive });
  }
}

function setEngineActiveState(nextActive) {
  const normalized = Boolean(nextActive);
  const changed = engineActive !== normalized;
  engineActive = normalized;
  if (lastStatus && typeof lastStatus === 'object') {
    lastStatus = { ...lastStatus, engine_active: engineActive };
  }
  updateBadge(connected, engineActive);
  if (changed) {
    broadcastToTabs({ kind: 'ENGINE_STATE', engineActive });
  }
}

function pickNavHudExtras(data) {
  const out = {};
  if (!data || typeof data !== 'object') return out;
  const pos = typeof data.nav_hud_position === 'string' ? data.nav_hud_position
    : (typeof data.position === 'string' ? data.position : null);
  if (pos) out.nav_hud_position = pos;
  if (typeof data.edit_mode === 'boolean') out.nav_hud_edit_mode = data.edit_mode;
  if (Object.prototype.hasOwnProperty.call(data, 'custom_pos')) out.nav_hud_custom_pos = data.custom_pos;
  if (typeof data.capture_visible === 'boolean') {
    out.nav_hud_capture_visible = data.capture_visible;
  } else if (typeof data.nav_hud_capture_visible === 'boolean') {
    out.nav_hud_capture_visible = data.nav_hud_capture_visible;
  }
  const zoomMode = typeof data.nav_hud_guide_zoom_mode === 'string' ? data.nav_hud_guide_zoom_mode
    : (typeof data.guide_zoom_mode === 'string' ? data.guide_zoom_mode : null);
  if (zoomMode) out.nav_hud_guide_zoom_mode = zoomMode;
  if (typeof data.mmap_overlay_mode === 'string' && data.mmap_overlay_mode) {
    out.mmap_overlay_mode = data.mmap_overlay_mode;
  }
  return out;
}

function syncStatusCacheFromEvent(data) {
  if (!data || !data.type) return;
  if (!lastStatus) lastStatus = {};

  if (typeof data.uipi_mismatch === 'boolean') {
    lastStatus = { ...lastStatus, uipi_mismatch: data.uipi_mismatch };
  } else if (typeof data.uipi_blocked === 'boolean') {
    lastStatus = { ...lastStatus, uipi_mismatch: data.uipi_blocked };
  }

  if (data.type === 'AUTO_SYNC_UPDATED' && typeof data.auto_sync_m === 'boolean') {
    lastStatus = { ...lastStatus, auto_sync_m: data.auto_sync_m };
  } else if (data.type === 'SINGLE_MONITOR_UPDATED' && typeof data.single_monitor_mode === 'boolean') {
    lastStatus = { ...lastStatus, single_monitor_mode: data.single_monitor_mode };
  } else if (data.type === 'ENGINE_STATE_UPDATED' && typeof data.engine_active === 'boolean') {
    setEngineActiveState(data.engine_active);
  } else if (data.type === 'LANGUAGE_UPDATED' && typeof data.language === 'string' && data.language) {
    lastStatus = { ...lastStatus, language: data.language };
  } else if (data.type === 'MINIMAP_TRACKING_UPDATED') {
    const val = typeof data.minimap_tracking === 'boolean'
      ? data.minimap_tracking
      : (typeof data.enabled === 'boolean' ? data.enabled : null);
    if (val !== null) {
      lastStatus = { ...lastStatus, minimap_tracking: val };
    }
  } else if (data.type === 'NAV_HUD_UPDATED') {
    const val = typeof data.nav_hud_enabled === 'boolean'
      ? data.nav_hud_enabled
      : (typeof data.enabled === 'boolean' ? data.enabled : null);
    if (val !== null) {
      lastStatus = { ...lastStatus, nav_hud_enabled: val };
    }
    lastStatus = { ...lastStatus, ...pickNavHudExtras(data) };
  } else if (data.type === 'RADAR_UPDATED') {
    const next = { ...lastStatus };
    const enabled = typeof data.radar_enabled === 'boolean'
      ? data.radar_enabled
      : (typeof data.enabled === 'boolean' ? data.enabled : null);
    if (enabled !== null) next.radar_enabled = enabled;
    if (typeof data.radar_zoom === 'number') next.radar_zoom = data.radar_zoom;
    if (typeof data.radar_opacity === 'number') next.radar_opacity = data.radar_opacity;
    if (Array.isArray(data.radar_rect)) next.radar_rect = data.radar_rect;
    lastStatus = next;
  } else if (data.type === 'LAN_COMPANION_UPDATED') {
    const running = typeof data.lan_companion_running === 'boolean'
      ? data.lan_companion_running
      : (typeof data.is_running === 'boolean'
          ? data.is_running
          : (typeof data.running === 'boolean' ? data.running : null));
    const next = { ...lastStatus };
    if (running !== null) next.lan_companion_running = running;
    const info = (data.info && typeof data.info === 'object') ? data.info : (data.url || data.pin || data.qr_svg ? data : null);
    if (info) {
      next.lan_companion = info;
    } else if (running === false) {
      next.lan_companion = { is_running: false };
    }
    lastStatus = next;
  } else if (data.type === 'AUDIO_UPDATED') {
    const next = { ...lastStatus };
    if (typeof data.audio_enabled === 'boolean') next.audio_enabled = data.audio_enabled;
    else if (typeof data.enabled === 'boolean') next.audio_enabled = data.enabled;
    if (typeof data.audio_volume === 'number') next.audio_volume = data.audio_volume;
    else if (typeof data.volume === 'number') next.audio_volume = data.volume;
    if (data.audio_cues && typeof data.audio_cues === 'object') {
      next.audio_cues = { ...(next.audio_cues || {}), ...data.audio_cues };
    }
    lastStatus = next;
  } else if (data.type === 'UIPI_STATUS_UPDATED') {
    const mismatch = typeof data.uipi_mismatch === 'boolean'
      ? data.uipi_mismatch
      : Boolean(data.uipi_blocked || data.needs_elevation);
    lastStatus = { ...lastStatus, uipi_mismatch: mismatch };
  } else if (data.type === 'APP_UPDATE_UPDATED') {
    applyAppUpdateSnapshot(data);
  } else if (data.type === 'HOTKEY_UPDATED') {
    const act = String(data.action || '').trim().toLowerCase();
    if (act) {
      const next = { ...lastStatus };
      if (data.hotkey) next[`hotkey_${act}`] = data.hotkey;
      if (data.display_name) next[`display_name_${act}`] = data.display_name;
      lastStatus = next;
    }
  } else if (data.type === 'GAMEPAD_UPDATED') {
    if (data.gamepad && typeof data.gamepad === 'object') {
      lastStatus = { ...lastStatus, gamepad: data.gamepad };
    }
  } else if (data.type === 'SYNC_POSITION_ONLY' && data.has_world_coords === true) {
    lastSync = {
      map_id: data.map_id ?? 2,
      map_name: data.map_name || '',
      area_name: data.area_name || '',
      lat: data.lat,
      lng: data.lng,
      is_underground: Boolean(data.is_underground),
      floor: data.floor_short || data.floor_name || 'G',
      ts: Date.now() / 1000
    };
  } else if ((data.type === 'MINIMAP_POSITION' || data.type === 'LIVE_POSITION') && typeof data.lat === 'number' && typeof data.lng === 'number') {
    const prev = lastSync || {};
    const nextMapId = data.map_id ?? prev.map_id ?? 2;
    const sameMap = prev.map_id === nextMapId;
    lastSync = {
      map_id: nextMapId,
      map_name: data.map_name || (sameMap ? prev.map_name : '') || '',
      area_name: data.area_name || (sameMap ? prev.area_name : '') || '',
      lat: data.lat,
      lng: data.lng,
      is_underground: typeof data.is_underground === 'boolean' ? data.is_underground : Boolean(sameMap && prev.is_underground),
      floor: data.floor_short || data.floor_name || (sameMap ? prev.floor : 'G') || 'G',
      ts: Date.now() / 1000
    };
  }
}

let autoReloadScheduledForVersion = '';

function stopPostUpdateReconnectWatch() {
  if (postUpdateReconnectTimer) {
    clearInterval(postUpdateReconnectTimer);
    postUpdateReconnectTimer = null;
  }
  postUpdateReconnectUntil = 0;
}

function startPostUpdateReconnectWatch() {
  postUpdateReconnectUntil = Date.now() + 65000;
  if (postUpdateReconnectTimer) return;
  postUpdateReconnectTimer = setInterval(() => {
    if (Date.now() > postUpdateReconnectUntil) {
      stopPostUpdateReconnectWatch();
      return;
    }
    refreshStatusQuietly().then((res) => {
      if (res && res.ok && res.data && typeof res.data.version === 'string') {
        maybeAutoReloadForAppUpgrade(res.data.version);
      }
    });
  }, 1500);
}

function applyAppUpdateSnapshot(data) {
  if (!data || typeof data !== 'object') return;
  lastUpdateState = { ...data };
  const mapData = (data.map_data && typeof data.map_data === 'object') ? data.map_data : {};
  const summary = {
    phase: typeof data.phase === 'string' ? data.phase : 'idle',
    has_update: Boolean(data.has_update),
    latest_version: typeof data.latest_version === 'string' && data.latest_version ? data.latest_version : null,
    can_one_click: Boolean(data.can_one_click),
    verified_ready: Boolean(data.verified_ready),
    progress_pct: typeof data.progress_pct === 'number' ? data.progress_pct : 0,
    app_update_mode: typeof data.app_update_mode === 'string'
      ? data.app_update_mode
      : (lastStatus && typeof lastStatus.app_update_mode === 'string' ? lastStatus.app_update_mode : 'notify'),
    auto_check_app_updates: typeof data.auto_check_app_updates === 'boolean'
      ? data.auto_check_app_updates
      : (lastStatus && typeof lastStatus.auto_check_app_updates === 'boolean' ? lastStatus.auto_check_app_updates : true),
    will_install_on_exit: Boolean(data.will_install_on_exit),
    auto_install_blocked: Boolean(data.auto_install_blocked),
    just_updated_from: typeof data.just_updated_from === 'string' && data.just_updated_from ? data.just_updated_from : null,
    map_data_phase: typeof mapData.phase === 'string' ? mapData.phase : 'idle',
    map_restart_recommended: Boolean(mapData.restart_recommended)
  };
  lastStatus = {
    ...(lastStatus || {}),
    app_update_mode: summary.app_update_mode,
    auto_check_app_updates: summary.auto_check_app_updates,
    app_update: summary
  };
  if (data.phase === 'installing') {
    startPostUpdateReconnectWatch();
  }
}

function parseSemverTuple(ver) {
  if (typeof ver !== 'string') return null;
  const clean = ver.trim().replace(/^v/i, '').split('-')[0];
  const parts = clean.split('.').map((p) => Number.parseInt(p, 10));
  if (parts.length < 2 || parts.some((n) => !Number.isFinite(n) || n < 0)) return null;
  return [parts[0] || 0, parts[1] || 0, parts[2] || 0];
}

function compareSemver(a, b) {
  const ta = parseSemverTuple(a);
  const tb = parseSemverTuple(b);
  if (!ta || !tb) return 0;
  for (let i = 0; i < 3; i += 1) {
    if (ta[i] !== tb[i]) return ta[i] - tb[i];
  }
  return 0;
}

function maybeAutoReloadForAppUpgrade(serverVersion) {
  if (typeof serverVersion !== 'string' || !serverVersion.trim()) return;
  let extVer = '';
  try {
    const manifest = chrome.runtime && typeof chrome.runtime.getManifest === 'function'
      ? chrome.runtime.getManifest()
      : null;
    extVer = manifest && manifest.version ? String(manifest.version) : '';
  } catch (e) {
    return;
  }
  if (!extVer || compareSemver(serverVersion, extVer) <= 0) return;

  const target = serverVersion.trim().replace(/^v/i, '');
  if (autoReloadScheduledForVersion === target) return;
  autoReloadScheduledForVersion = target;

  const triggerOnce = () => {
    setTimeout(() => {
      try {
        if (chrome.runtime && typeof chrome.runtime.reload === 'function') {
          chrome.runtime.reload();
        }
      } catch (e) {}
    }, 1200);
  };

  try {
    if (chrome.storage && chrome.storage.session && typeof chrome.storage.session.get === 'function') {
      chrome.storage.session.get({ gh_auto_reloaded_ver: '' }, (stored) => {
        void (chrome.runtime && chrome.runtime.lastError);
        if (stored && stored.gh_auto_reloaded_ver === target) return;
        chrome.storage.session.set({ gh_auto_reloaded_ver: target }, () => {
          void (chrome.runtime && chrome.runtime.lastError);
          triggerOnce();
        });
      });
      return;
    }
  } catch (e) {}

  triggerOnce();
}

function syncStatusCacheFromApi(path, ok, data) {
  if (!ok || !data || typeof data !== 'object') return;
  if (path.startsWith('/status')) {
    const normalized = { ...data };
    if (typeof normalized.uipi_mismatch !== 'boolean' && typeof normalized.uipi_blocked === 'boolean') {
      normalized.uipi_mismatch = normalized.uipi_blocked;
    }
    if (typeof normalized.lan_companion_running !== 'boolean') {
      if (normalized.lan_companion && typeof normalized.lan_companion.is_running === 'boolean') {
        normalized.lan_companion_running = normalized.lan_companion.is_running;
      } else if (typeof normalized.lan_companion_enabled === 'boolean') {
        normalized.lan_companion_running = normalized.lan_companion_enabled;
      }
    }
    lastStatus = normalized;
    if (typeof data.version === 'string' && data.version) {
      maybeAutoReloadForAppUpgrade(data.version);
    }
    if (typeof data.engine_active === 'boolean') {
      engineActive = data.engine_active;
    }
    if (Object.prototype.hasOwnProperty.call(data, 'last_sync')) {
      lastSync = data.last_sync || null;
    }
    if (typeof data.latest_seq === 'number') {
      if (lastEventSeq < 0 || data.latest_seq < lastEventSeq) {
        lastEventSeq = data.latest_seq;
      }
    }
  } else if (path.startsWith('/set_engine_state') && typeof data.engine_active === 'boolean') {
    engineActive = data.engine_active;
    lastStatus = { ...(lastStatus || {}), engine_active: engineActive };
  } else if (path.startsWith('/set_auto_sync') && typeof data.auto_sync_m === 'boolean') {
    lastStatus = { ...(lastStatus || {}), auto_sync_m: data.auto_sync_m };
  } else if (path.startsWith('/set_single_monitor') && typeof data.single_monitor_mode === 'boolean') {
    lastStatus = { ...(lastStatus || {}), single_monitor_mode: data.single_monitor_mode };
  } else if (path.startsWith('/set_language') && typeof data.language === 'string' && data.language) {
    lastStatus = { ...(lastStatus || {}), language: data.language };
  } else if (path.startsWith('/set_minimap_tracking')) {
    const val = typeof data.minimap_tracking === 'boolean'
      ? data.minimap_tracking
      : (typeof data.enabled === 'boolean' ? data.enabled : null);
    if (val !== null) {
      lastStatus = { ...(lastStatus || {}), minimap_tracking: val };
    }
  } else if (path.startsWith('/set_nav_hud')) {
    const val = typeof data.nav_hud_enabled === 'boolean'
      ? data.nav_hud_enabled
      : (typeof data.enabled === 'boolean' ? data.enabled : null);
    if (val !== null) {
      lastStatus = { ...(lastStatus || {}), nav_hud_enabled: val };
    }
    lastStatus = { ...(lastStatus || {}), ...pickNavHudExtras(data) };
  } else if (path.startsWith('/set_radar')) {
    const next = { ...(lastStatus || {}) };
    const enabled = typeof data.radar_enabled === 'boolean'
      ? data.radar_enabled
      : (typeof data.enabled === 'boolean' ? data.enabled : null);
    if (enabled !== null) next.radar_enabled = enabled;
    if (typeof data.radar_zoom === 'number') next.radar_zoom = data.radar_zoom;
    if (typeof data.radar_opacity === 'number') next.radar_opacity = data.radar_opacity;
    if (Array.isArray(data.radar_rect)) next.radar_rect = data.radar_rect;
    lastStatus = next;
  } else if (path.startsWith('/set_audio')) {
    const next = { ...(lastStatus || {}) };
    if (typeof data.audio_enabled === 'boolean') next.audio_enabled = data.audio_enabled;
    if (typeof data.audio_volume === 'number') next.audio_volume = data.audio_volume;
    if (data.audio_cues && typeof data.audio_cues === 'object') {
      next.audio_cues = { ...(next.audio_cues || {}), ...data.audio_cues };
    }
    lastStatus = next;
  } else if (path.startsWith('/lan_companion')) {
    const info = (data.info && typeof data.info === 'object') ? data.info : data;
    const running = typeof data.lan_companion_running === 'boolean'
      ? data.lan_companion_running
      : (typeof info.is_running === 'boolean'
          ? info.is_running
          : (typeof data.is_running === 'boolean'
              ? data.is_running
              : (typeof data.running === 'boolean' ? data.running : null)));
    const next = { ...(lastStatus || {}) };
    if (running !== null) next.lan_companion_running = running;
    next.lan_companion = running === false ? { is_running: false } : info;
    lastStatus = next;
  } else if (path.startsWith('/set_hotkey') && data.results && typeof data.results === 'object') {
    const next = { ...(lastStatus || {}) };
    for (const act of ['debug', 'switch', 'nav_mark', 'nav_undo', 'nav_guide', 'nav_guide_next', 'nav_next', 'nav_layout', 'nav_toggle', 'nav_unlock', 'nav_detour', 'radar_toggle', 'route_prev', 'route_next']) {
      const r = data.results[act];
      if (r && r.ok) {
        if (r.hotkey) next[`hotkey_${act}`] = r.hotkey;
        if (r.display_name) next[`display_name_${act}`] = r.display_name;
      }
    }
    lastStatus = next;
  } else if (path.startsWith('/remap_external_hotkey') && data.ok && data.claim_updated && typeof data.claim_updated === 'object') {
    const cu = data.claim_updated;
    if (cu.action) {
      const next = { ...(lastStatus || {}) };
      if (cu.hotkey) next[`hotkey_${cu.action}`] = cu.hotkey;
      if (cu.display_name) next[`display_name_${cu.action}`] = cu.display_name;
      lastStatus = next;
    }
  } else if (path.startsWith('/app_update')) {
    applyAppUpdateSnapshot(data);
  }
}

async function ensureFirefoxAuthToken(forceRefresh = false) {
  if (!IS_FIREFOX_EXT) return null;
  if (!forceRefresh && firefoxAuthToken) return firefoxAuthToken;
  if (firefoxTokenInflight) return firefoxTokenInflight;
  firefoxTokenInflight = (async () => {
    const res = await sendNativeHostMessage({ cmd: 'ping' });
    if (res && typeof res.firefox_token === 'string' && res.firefox_token.trim()) {
      firefoxAuthToken = res.firefox_token.trim();
    }
    return firefoxAuthToken;
  })();
  try {
    return await firefoxTokenInflight;
  } finally {
    firefoxTokenInflight = null;
  }
}

async function fetchApi(
  path,
  method = 'GET',
  body = undefined,
  timeoutMs = 12000,
  extraHeaders = null
) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    if (IS_FIREFOX_EXT) {
      await ensureFirefoxAuthToken(false);
    }
    const buildOpts = () => {
      const hdrs = extraHeaders && typeof extraHeaders === 'object' ? { ...extraHeaders } : {};
      if (IS_FIREFOX_EXT && firefoxAuthToken) {
        hdrs['X-GH-Firefox-Token'] = firefoxAuthToken;
      }
      const opts = {
        method: method || 'GET',
        cache: 'no-store',
        signal: controller.signal
      };
      if (body !== undefined && opts.method !== 'GET' && opts.method !== 'HEAD') {
        hdrs['Content-Type'] = 'application/json';
        opts.body = typeof body === 'string' ? body : JSON.stringify(body);
      }
      if (Object.keys(hdrs).length > 0) {
        opts.headers = hdrs;
      }
      return opts;
    };

    let res = await fetch(`${API_BASE}${path}`, buildOpts());
    if (IS_FIREFOX_EXT && res.status === 403) {
      const refreshed = await ensureFirefoxAuthToken(true);
      if (refreshed) {
        res = await fetch(`${API_BASE}${path}`, buildOpts());
      }
    }
    const text = await res.text();
    let parsed = null;
    if (text) {
      try {
        parsed = JSON.parse(text);
      } catch (e) {
        parsed = { raw: text };
      }
    }

    syncStatusCacheFromApi(path, res.ok, parsed);
    if (path.startsWith('/status')) {
      setConnectionState(res.ok);
    } else if (res.ok || res.status !== 403) {
      setConnectionState(true);
    }
    return {
      ok: res.ok,
      status: res.status,
      data: parsed,
      error: res.ok ? null : (parsed && parsed.error) || `HTTP ${res.status}`
    };
  } catch (err) {
    setConnectionState(false);
    return {
      ok: false,
      status: 0,
      data: null,
      error: (err && err.message) ? err.message : 'Network error'
    };
  } finally {
    clearTimeout(timer);
  }
}

function sendNativeHostMessage(payload) {
  return new Promise((resolve) => {
    try {
      if (typeof chrome === 'undefined' || !chrome.runtime || typeof chrome.runtime.sendNativeMessage !== 'function') {
        resolve({ ok: false, error: 'Native messaging API unavailable', lastError: true });
        return;
      }
      chrome.runtime.sendNativeMessage(NATIVE_HOST_NAME, payload, (response) => {
        const err = chrome.runtime.lastError;
        if (err) {
          resolve({ ok: false, error: err.message || 'Native host error', lastError: true });
          return;
        }
        if (!response || typeof response !== 'object') {
          resolve({ ok: false, error: 'Empty native host response' });
          return;
        }
        if (typeof response.firefox_token === 'string' && response.firefox_token.trim()) {
          firefoxAuthToken = response.firefox_token.trim();
        }
        resolve(response);
      });
    } catch (e) {
      resolve({ ok: false, error: (e && e.message) ? e.message : 'sendNativeMessage failed', lastError: true });
    }
  });
}

async function refreshStatusQuietly() {
  return fetchApi('/status', 'GET', undefined, 2500);
}

async function handleSetEnginePower(active) {
  const wantActive = Boolean(active);

  if (!wantActive) {
    const res = await fetchApi('/set_engine_state', 'POST', { active: false }, 2500);
    if (res && res.ok) {
      setEngineActiveState(Boolean(res.data && typeof res.data.engine_active === 'boolean' ? res.data.engine_active : false));
      return { ok: true, engine_active: engineActive, via: 'http' };
    }
    engineActive = false;
    updateBadge(connected, false);
    return { ok: true, engine_active: false, alreadyOffline: true };
  }

  // active === true: first try HTTP wake from Standby
  const httpRes = await fetchApi('/set_engine_state', 'POST', { active: true }, 2500);
  if (httpRes && httpRes.ok) {
    setEngineActiveState(Boolean(httpRes.data && typeof httpRes.data.engine_active === 'boolean' ? httpRes.data.engine_active : true));
    await refreshStatusQuietly();
    ensurePolling();
    return { ok: true, engine_active: engineActive, via: 'http' };
  }

  // HTTP failed (Desktop App completely closed) -> launch via Native Messaging Host
  const nativeRes = await sendNativeHostMessage({ cmd: 'start_server' });
  if (!nativeRes || !nativeRes.ok) {
    return {
      ok: false,
      needNativeHost: true,
      error: (nativeRes && nativeRes.error) ? nativeRes.error : 'Native host unavailable'
    };
  }

  // Wait briefly for HTTP server on 127.0.0.1:8765 to accept connections
  let statusRes = null;
  for (let attempt = 0; attempt < 6; attempt++) {
    await sleep(attempt === 0 ? 300 : 450);
    statusRes = await refreshStatusQuietly();
    if (statusRes && statusRes.ok) {
      break;
    }
  }

  if (statusRes && statusRes.ok) {
    if (statusRes.data && statusRes.data.engine_active === false) {
      await fetchApi('/set_engine_state', 'POST', { active: true }, 2500);
    } else {
      setEngineActiveState(true);
    }
    ensurePolling();
    return { ok: true, engine_active: true, via: 'native_host' };
  }

  return {
    ok: false,
    error: 'Đã khởi động app nhưng server HTTP chưa kịp phản hồi, hãy thử lại sau vài giây.'
  };
}

async function handleHardShutdown(preferNative = false) {
  stopPolling();
  let via = null;
  let httpRes = null;
  let nativeRes = null;

  if (!preferNative) {
    httpRes = await fetchApi('/shutdown', 'POST', {}, 3000);
    if (httpRes && httpRes.ok) {
      via = 'http';
    }
  }

  if (!via) {
    nativeRes = await sendNativeHostMessage({ cmd: 'stop_server', mode: 'shutdown' });
    if (nativeRes && nativeRes.ok) {
      via = 'native_host';
    }
  }

  connected = false;
  engineActive = false;
  lastEventSeq = -1;
  if (lastStatus && typeof lastStatus === 'object') {
    lastStatus = { ...lastStatus, engine_active: false };
  }
  updateBadge(false, false);
  broadcastToTabs({ kind: 'CONNECTION_STATUS', connected: false, engineActive: false });

  if (ports.size > 0) {
    setTimeout(() => {
      if (ports.size > 0 && !connected) {
        ensurePolling();
      }
    }, 2000);
  }

  if (via) {
    return { ok: true, via };
  }
  return {
    ok: false,
    alreadyOffline: true,
    error: (nativeRes && nativeRes.error) || (httpRes && httpRes.error) || 'Desktop app is already offline'
  };
}

function stopPolling() {
  pollGeneration += 1;
  if (pollTimer) {
    clearTimeout(pollTimer);
    pollTimer = null;
  }
  if (pollAbortController) {
    try {
      pollAbortController.abort();
    } catch (e) {}
    pollAbortController = null;
  }
  pollInFlight = false;
}

function scheduleNextPoll(gen, delayMs) {
  if (gen !== pollGeneration || ports.size === 0) return;
  if (pollTimer) clearTimeout(pollTimer);
  pollTimer = setTimeout(() => {
    pollTimer = null;
    pollLoop(gen);
  }, delayMs);
}

async function focusBestMapTab(targetProvider = null) {
  try {
    const tabs = await EXT.tabs.query({ url: GHMapProviders.ALL_TAB_QUERY_URLS });
    if (!Array.isArray(tabs) || tabs.length === 0) return;

    const wantedProvider = (typeof targetProvider === 'string' && targetProvider.trim())
      ? targetProvider.trim().toLowerCase()
      : ((lastStatus && typeof lastStatus.active_map_provider === 'string' && lastStatus.active_map_provider.trim())
          ? lastStatus.active_map_provider.trim().toLowerCase()
          : null);

    // Multi-browser guard: when the desktop app explicitly requests a specific provider
    // (e.g. Edge has AppSample while Chrome has HoYoLAB), a browser that does NOT host any
    // tab for `wantedProvider` MUST NOT call windows.update(focused:true) and steal focus.
    if (wantedProvider) {
      const hasMatchingProvider = tabs.some(
        (t) => t && typeof t.url === 'string' && GHMapProviders.detectProviderFromUrl(t.url) === wantedProvider
      );
      if (!hasMatchingProvider) return;
    }

    const connectedTabIds = new Set();
    for (const port of ports) {
      const tid = port && port.sender && port.sender.tab && port.sender.tab.id;
      if (typeof tid === 'number') connectedTabIds.add(tid);
    }

    const scoreTab = (t) => {
      const url = String((t && t.url) || '');
      const prov = GHMapProviders.detectProviderFromUrl(url);
      let score = 0;
      if (prov) score += 100;
      if (wantedProvider && prov === wantedProvider) score += 80;
      if (typeof primaryMapTabId === 'number' && t && t.id === primaryMapTabId) score += 40;
      if (connectedTabIds.has(t.id)) score += 20;
      if (t.active) score += 5;
      return score;
    };

    let best = tabs[0];
    let bestScore = scoreTab(best);
    for (let i = 1; i < tabs.length; i++) {
      const s = scoreTab(tabs[i]);
      if (s > bestScore) {
        best = tabs[i];
        bestScore = s;
      }
    }
    if (!best || typeof best.id !== 'number') return;

    if (!best.active) {
      await EXT.tabs.update(best.id, { active: true });
    }
    if (typeof best.windowId === 'number') {
      await EXT.windows.update(best.windowId, { focused: true }).catch(() => {});
    }
  } catch (e) {
    // Best-effort tab focus
  }
}

async function pollLoop(gen) {
  if (gen !== pollGeneration || ports.size === 0 || pollInFlight) return;
  pollInFlight = true;

  const controller = new AbortController();
  pollAbortController = controller;
  const timeoutId = setTimeout(() => controller.abort(), 20000);

  let nextDelay = 20;
  try {
    if (IS_FIREFOX_EXT) {
      await ensureFirefoxAuthToken(false);
    }
    const buildPollOpts = () => {
      const opts = {
        cache: 'no-store',
        signal: controller.signal
      };
      if (IS_FIREFOX_EXT && firefoxAuthToken) {
        opts.headers = { 'X-GH-Firefox-Token': firefoxAuthToken };
      }
      return opts;
    };
    let res = await fetch(`${API_BASE}/poll?since=${lastEventSeq}`, buildPollOpts());
    if (IS_FIREFOX_EXT && res.status === 403) {
      const refreshed = await ensureFirefoxAuthToken(true);
      if (refreshed) {
        res = await fetch(`${API_BASE}/poll?since=${lastEventSeq}`, buildPollOpts());
      }
    }
    if (gen !== pollGeneration) return;
    if (!res.ok) throw new Error(`HTTP ${res.status}`);

    const data = await res.json();
    if (gen !== pollGeneration) return;

    const wasConnected = connected;

    if (data && typeof data._seq === 'number') {
      if (data.type === 'HEARTBEAT') {
        if (lastEventSeq < 0 || data._seq < lastEventSeq) {
          lastEventSeq = data._seq;
        }
      } else {
        lastEventSeq = data._seq;
      }
    }

    if (data && data.type === 'SHUTDOWN') {
      engineActive = false;
      setConnectionState(false);
      lastEventSeq = -1;
      nextDelay = 1000;
    } else {
      if (data && typeof data.engine_active === 'boolean') {
        engineActive = data.engine_active;
      }
      if (data && data.type && data.type !== 'HEARTBEAT') {
        syncStatusCacheFromEvent(data);
        setConnectionState(true);
        if (data.type === 'FOCUS_MAP_TAB') {
          focusBestMapTab(data.target_provider || null);
        }
        if (data.type === 'DIAGNOSTIC_CAPTURED' && data.folder_name) {
          attachHoYoLABViewportToBundle(data.folder_name);
        }
        if (data.type === 'UNINSTALL_EXTENSION') {
          try {
            if (typeof chrome !== 'undefined' && chrome.management && typeof chrome.management.uninstallSelf === 'function') {
              chrome.management.uninstallSelf({ showConfirmDialog: true }, () => {
                void (chrome.runtime && chrome.runtime.lastError);
              });
            }
          } catch (e) {}
        }
        broadcastToTabs({ kind: 'SERVER_EVENT', data });
      } else {
        setConnectionState(true);
      }
      if (!wasConnected) {
        refreshStatusQuietly();
      }
    }
  } catch (err) {
    if (gen !== pollGeneration) return;
    setConnectionState(false);
    nextDelay = 1000;
  } finally {
    clearTimeout(timeoutId);
    if (pollAbortController === controller) {
      pollAbortController = null;
    }
    pollInFlight = false;
  }

  if (gen === pollGeneration && ports.size > 0) {
    scheduleNextPoll(gen, nextDelay);
  }
}

function ensurePolling() {
  if (ports.size === 0) return;
  if (pollInFlight || pollTimer) return;
  const gen = ++pollGeneration;
  pollLoop(gen);
}

function ensureAlarm() {
  try {
    chrome.alarms.create(ALARM_NAME, { periodInMinutes: 1 });
  } catch (e) {}
}

function getConnectedPortForTab(tabId) {
  if (typeof tabId !== 'number') return null;
  for (const p of ports) {
    if (p && p.sender && p.sender.tab && p.sender.tab.id === tabId) return p;
  }
  return null;
}

function setPrimaryMapTab(tabId, requestRefresh = false) {
  if (typeof tabId !== 'number') return;
  const changed = primaryMapTabId !== tabId;
  primaryMapTabId = tabId;
  if (changed && requestRefresh) {
    const port = getConnectedPortForTab(tabId);
    if (port) {
      try {
        port.postMessage({
          kind: 'SERVER_EVENT',
          data: { type: 'GH_CMD_REFRESH_PINS', _local_cmd: true }
        });
      } catch (e) {}
    }
  }
}

function resolvePrimaryMapTabId() {
  if (typeof primaryMapTabId === 'number' && getConnectedPortForTab(primaryMapTabId)) {
    return primaryMapTabId;
  }
  const activePorts = Array.from(ports);
  const chosen = activePorts.find((p) => p && p.sender && p.sender.tab && p.sender.tab.active)
    || activePorts[activePorts.length - 1]
    || null;
  primaryMapTabId = (chosen && chosen.sender && chosen.sender.tab && typeof chosen.sender.tab.id === 'number')
    ? chosen.sender.tab.id
    : null;
  return primaryMapTabId;
}

try {
  if (typeof chrome !== 'undefined' && chrome.tabs && chrome.tabs.onActivated) {
    chrome.tabs.onActivated.addListener((info) => {
      if (info && typeof info.tabId === 'number' && getConnectedPortForTab(info.tabId)) {
        setPrimaryMapTab(info.tabId, true);
      }
    });
  }
  if (typeof chrome !== 'undefined' && chrome.windows && chrome.windows.onFocusChanged) {
    try {
      if (typeof chrome.windows.getLastFocused === 'function') {
        chrome.windows.getLastFocused({}, (win) => {
          void (chrome.runtime && chrome.runtime.lastError);
          if (win && win.focused && typeof win.id === 'number' && win.id >= 0) {
            focusedWindowId = win.id;
          } else if (win) {
            focusedWindowId = -1;
          }
        });
      }
    } catch (e) {}
    chrome.windows.onFocusChanged.addListener((winId) => {
      if (typeof winId !== 'number' || winId < 0) {
        focusedWindowId = -1;
        return;
      }
      focusedWindowId = winId;
      try {
        chrome.tabs.query({ active: true, windowId: winId }, (tabs) => {
          void (chrome.runtime && chrome.runtime.lastError);
          const t = Array.isArray(tabs) ? tabs[0] : null;
          if (t && typeof t.id === 'number' && getConnectedPortForTab(t.id)) {
            setPrimaryMapTab(t.id, true);
          }
        });
      } catch (e) {}
    });
  }
} catch (e) {}

chrome.runtime.onConnect.addListener((port) => {
  if (!port || port.name !== 'gh-map-tab') return;
  const isFirstTab = ports.size === 0;
  ports.add(port);
  const tabId = (port.sender && port.sender.tab && typeof port.sender.tab.id === 'number')
    ? port.sender.tab.id
    : null;
  if (tabId !== null && (primaryMapTabId === null || (port.sender.tab && port.sender.tab.active))) {
    primaryMapTabId = tabId;
  }

  try {
    port.postMessage({ kind: 'CONNECTION_STATUS', connected, engineActive });
  } catch (e) {}

  port.onMessage.addListener((msg) => {
    if (msg && msg.type === 'PING') {
      ensurePolling();
    }
  });

  port.onDisconnect.addListener(() => {
    ports.delete(port);
    if (tabId !== null && primaryMapTabId === tabId) {
      primaryMapTabId = null;
      const nextPrimary = resolvePrimaryMapTabId();
      if (nextPrimary !== null) {
        const nextPort = getConnectedPortForTab(nextPrimary);
        if (nextPort) {
          try {
            nextPort.postMessage({
              kind: 'SERVER_EVENT',
              data: { type: 'GH_CMD_REFRESH_PINS', _local_cmd: true }
            });
          } catch (e) {}
        }
      }
    }
    if (ports.size === 0) {
      stopPolling();
    }
  });

  if (isFirstTab && !lastStatus) {
    refreshStatusQuietly().finally(() => ensurePolling());
  } else {
    ensurePolling();
  }
});

let nonForceReinjectPromise = null;

async function tabHasLiveBridge(tabId) {
  try {
    const results = await EXT.scripting.executeScript({
      target: { tabId },
      func: () => {
        const alive = Boolean(
          window.__gh_bridge_alive &&
          typeof chrome !== 'undefined' &&
          chrome.runtime &&
          chrome.runtime.id &&
          window.__gh_bridge_runtime_id === chrome.runtime.id
        );
        if (alive && typeof window.__gh_bridge_reconnect_now === 'function') {
          try {
            window.__gh_bridge_reconnect_now();
          } catch (e) {}
        }
        return alive;
      }
    });
    return Boolean(results && results[0] && results[0].result === true);
  } catch (e) {
    return false;
  }
}

function reinjectOpenMapTabs(opts = {}) {
  const forceAll = Boolean(opts && opts.forceAll);
  if (!forceAll && nonForceReinjectPromise) {
    return nonForceReinjectPromise;
  }
  const run = new Promise((resolve) => {
    try {
      if (
        typeof chrome === 'undefined' ||
        !chrome.tabs ||
        typeof chrome.tabs.query !== 'function' ||
        !EXT.scripting ||
        typeof EXT.scripting.executeScript !== 'function'
      ) {
        resolve({ ok: false, injected: 0, reconnected: 0 });
        return;
      }
      const connectedTabIds = new Set();
      for (const p of ports) {
        if (p && p.sender && p.sender.tab && typeof p.sender.tab.id === 'number') {
          connectedTabIds.add(p.sender.tab.id);
        }
      }
      chrome.tabs.query({ url: GHMapProviders.ALL_TAB_QUERY_URLS }, (tabs) => {
        void chrome.runtime.lastError;
        const targets = Array.isArray(tabs)
          ? tabs.filter(
              (t) =>
                t &&
                typeof t.id === 'number' &&
                typeof t.url === 'string' &&
                GHMapProviders.isSupportedMapUrl(t.url) &&
                (forceAll || !connectedTabIds.has(t.id))
            )
          : [];
        if (targets.length === 0) {
          resolve({ ok: true, injected: 0, reconnected: 0 });
          return;
        }
        let injected = 0;
        let reconnected = 0;
        Promise.all(
          targets.map(async (tab) => {
            try {
              if (!forceAll && (await tabHasLiveBridge(tab.id))) {
                reconnected += 1;
                return;
              }
              await EXT.scripting.executeScript({
                target: { tabId: tab.id },
                files: ['content_bridge.js', 'i18n_bridge.js']
              });
              await EXT.scripting.executeScript({
                target: { tabId: tab.id },
                world: 'MAIN',
                files: ['i18n.js', 'coord_transform.js', 'provider_runtime.js', 'page_main.js']
              });
              injected += 1;
            } catch (e) {}
          })
        ).then(() => resolve({ ok: true, injected, reconnected }));
      });
    } catch (e) {
      resolve({ ok: false, injected: 0, reconnected: 0 });
    }
  });
  if (!forceAll) {
    nonForceReinjectPromise = run;
    run.finally(() => {
      if (nonForceReinjectPromise === run) {
        nonForceReinjectPromise = null;
      }
    });
  }
  return run;
}

function forwardCommandToMapTab(cmdType, payload = {}, broadcastAll = false, opts = {}) {
  return new Promise(async (resolve) => {
    if (ports.size === 0) {
      await reinjectOpenMapTabs();
      if (ports.size === 0) {
        await sleep(220);
      }
    }
    const requiredProvider = (opts && typeof opts.requiredProvider === 'string' && opts.requiredProvider.trim())
      ? opts.requiredProvider.trim().toLowerCase()
      : null;
    const preferredProvider = requiredProvider
      || (opts && typeof opts.preferredProvider === 'string' && opts.preferredProvider.trim()
          ? opts.preferredProvider.trim().toLowerCase()
          : ((lastStatus && typeof lastStatus.active_map_provider === 'string' && lastStatus.active_map_provider.trim())
              ? lastStatus.active_map_provider.trim().toLowerCase()
              : null));

    const allPorts = Array.from(ports);
    const activePorts = requiredProvider
      ? allPorts.filter((p) => {
          const url = p && p.sender && p.sender.tab && p.sender.tab.url;
          return GHMapProviders.detectProviderFromUrl(url) === requiredProvider;
        })
      : allPorts;
    if (activePorts.length === 0) {
      resolve({
        ok: false,
        noTab: true,
        error: requiredProvider === 'hoyolab'
          ? 'No HoYoLAB Map tab connected'
          : 'No supported Map tab connected'
      });
      return;
    }

    const envelope = {
      kind: 'SERVER_EVENT',
      data: {
        ...payload,
        type: cmdType,
        _local_cmd: true
      }
    };

    if (broadcastAll) {
      let sent = 0;
      for (const port of activePorts) {
        try {
          port.postMessage(envelope);
          sent += 1;
        } catch (e) {
          ports.delete(port);
        }
      }
      resolve(sent > 0 ? { ok: true, count: sent } : { ok: false, noTab: true, error: 'No HoYoLAB Map tab connected' });
      return;
    }

    const pickAndSend = (preferredTabId) => {
      let chosen = null;
      if (typeof preferredTabId === 'number') {
        chosen = activePorts.find((p) => p && p.sender && p.sender.tab && p.sender.tab.id === preferredTabId) || null;
      }
      if (!chosen && preferredProvider) {
        chosen = activePorts.find((p) => {
          const url = p && p.sender && p.sender.tab && p.sender.tab.url;
          return GHMapProviders.detectProviderFromUrl(url) === preferredProvider;
        }) || null;
      }
      if (!chosen) {
        chosen = activePorts.find((p) => p && p.sender && p.sender.tab && p.sender.tab.active) || activePorts[activePorts.length - 1];
      }
      if (!chosen) {
        resolve({ ok: false, noTab: true, error: 'No HoYoLAB Map tab connected' });
        return;
      }
      try {
        chosen.postMessage(envelope);
        const tabId = (chosen.sender && chosen.sender.tab && typeof chosen.sender.tab.id === 'number')
          ? chosen.sender.tab.id
          : null;
        resolve({ ok: true, tabId });
      } catch (e) {
        ports.delete(chosen);
        resolve({ ok: false, noTab: true, error: (e && e.message) ? e.message : 'Failed to post to map tab' });
      }
    };

    try {
      chrome.tabs.query({ url: GHMapProviders.ALL_TAB_QUERY_URLS }, (tabs) => {
        void chrome.runtime.lastError;
        const filtered = Array.isArray(tabs)
          ? tabs.filter((t) => {
              if (!t || typeof t.url !== 'string') return false;
              const p = GHMapProviders.detectProviderFromUrl(t.url);
              if (!p) return false;
              return !requiredProvider || p === requiredProvider;
            })
          : [];
        const activeMapTab =
          (preferredProvider && filtered.find((t) => t.active && GHMapProviders.detectProviderFromUrl(t.url) === preferredProvider)) ||
          (preferredProvider && filtered.find((t) => t.id === primaryMapTabId && GHMapProviders.detectProviderFromUrl(t.url) === preferredProvider)) ||
          (preferredProvider && filtered.find((t) => GHMapProviders.detectProviderFromUrl(t.url) === preferredProvider)) ||
          filtered.find((t) => t.active) ||
          filtered.find((t) => typeof t.id === 'number' && t.id === primaryMapTabId) ||
          filtered[0] ||
          null;
        pickAndSend(activeMapTab && typeof activeMapTab.id === 'number' ? activeMapTab.id : null);
      });
    } catch (e) {
      pickAndSend(null);
    }
  });
}

function getSanitizedExtensionInfo(extra = {}) {
  let extVersion = '5.11.0';
  try {
    const manifest = chrome.runtime && typeof chrome.runtime.getManifest === 'function'
      ? chrome.runtime.getManifest()
      : null;
    if (manifest && manifest.version) {
      extVersion = String(manifest.version);
    }
  } catch (e) {}

  let browserFamily = 'Chromium';
  try {
    const ua = (typeof navigator !== 'undefined' && navigator.userAgent) ? String(navigator.userAgent) : '';
    const ff = ua.match(/Firefox\/(\d+)/);
    const edg = ua.match(/Edg\/(\d+)/);
    const opr = ua.match(/OPR\/(\d+)/);
    const chr = ua.match(/Chrome\/(\d+)/);
    if (ff) browserFamily = `Firefox ${ff[1]}`;
    else if (edg) browserFamily = `Edge ${edg[1]}`;
    else if (opr) browserFamily = `Opera ${opr[1]}`;
    else if (chr) browserFamily = `Chrome/Chromium ${chr[1]}`;
  } catch (e) {}

  return {
    extension_version: extVersion,
    browser_family: browserFamily,
    connected_map_tabs: ports.size,
    compact_ui_enabled: Boolean(extra.compact_ui_enabled),
    lang: typeof extra.lang === 'string' && extra.lang ? extra.lang : 'vi'
  };
}

function captureHoYoLABMapViewport() {
  return new Promise((resolve) => {
    try {
      if (
        typeof chrome === 'undefined' ||
        !chrome.tabs ||
        typeof chrome.tabs.query !== 'function' ||
        typeof chrome.tabs.captureVisibleTab !== 'function'
      ) {
        resolve({ ok: false, reason: 'capture_api_unavailable' });
        return;
      }

      chrome.tabs.query({ active: true, url: GHMapProviders.ALL_TAB_QUERY_URLS }, (tabs) => {
        const qErr = chrome.runtime && chrome.runtime.lastError;
        if (qErr) {
          resolve({ ok: false, reason: 'tab_query_error' });
          return;
        }
        const candidates = Array.isArray(tabs)
          ? tabs.filter(
              (t) =>
                t &&
                typeof t.id === 'number' &&
                typeof t.windowId === 'number' &&
                typeof t.url === 'string' &&
                GHMapProviders.isSupportedMapUrl(t.url)
            )
          : [];
        if (candidates.length === 0) {
          resolve({ ok: false, reason: 'no_active_map_tab' });
          return;
        }

        const pickTab = async () => {
          const activeProv = (lastStatus && typeof lastStatus.active_map_provider === 'string' && lastStatus.active_map_provider.trim())
            ? lastStatus.active_map_provider.trim().toLowerCase()
            : null;
          const orderedCandidates = activeProv
            ? [
                ...candidates.filter((t) => GHMapProviders.detectProviderFromUrl(t.url) === activeProv),
                ...candidates.filter((t) => GHMapProviders.detectProviderFromUrl(t.url) !== activeProv)
              ]
            : candidates;
          let chosen = orderedCandidates[0];
          for (const t of orderedCandidates) {
            try {
              const win = await new Promise((resWin) => {
                chrome.windows.get(t.windowId, (w) => {
                  void (chrome.runtime && chrome.runtime.lastError);
                  resWin(w || null);
                });
              });
              if (win && win.focused && win.state !== 'minimized') {
                chosen = t;
                break;
              }
            } catch (e) {}
          }

          const targetWin = await new Promise((resWin) => {
            chrome.windows.get(chosen.windowId, (w) => {
              void (chrome.runtime && chrome.runtime.lastError);
              resWin(w || null);
            });
          });
          if (!targetWin || targetWin.state === 'minimized') {
            resolve({ ok: false, reason: 'window_minimized' });
            return;
          }

          const chosenProvider = GHMapProviders.detectProviderFromUrl(chosen.url) || 'hoyolab';
          const privacyCss = GHMapProviders.getPrivacyMaskCss(chosenProvider);

          const applyPrivacyMask = async () => {
            if (!EXT.scripting || typeof EXT.scripting.executeScript !== 'function') return false;
            try {
              await EXT.scripting.executeScript({
                target: { tabId: chosen.id },
                args: [privacyCss],
                func: (cssText) => {
                  const old = document.getElementById('gh-diag-privacy-mask');
                  if (old) old.remove();
                  const st = document.createElement('style');
                  st.id = 'gh-diag-privacy-mask';
                  st.textContent = cssText;
                  (document.head || document.documentElement).appendChild(st);
                  return new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
                }
              });
              return true;
            } catch (e) {
              return false;
            }
          };

          const removePrivacyMask = async () => {
            if (!EXT.scripting || typeof EXT.scripting.executeScript !== 'function') return;
            try {
              await EXT.scripting.executeScript({
                target: { tabId: chosen.id },
                func: () => {
                  const el = document.getElementById('gh-diag-privacy-mask');
                  if (el) el.remove();
                }
              });
            } catch (e) {}
          };

          const isChosenTabStillActive = () => new Promise((resTab) => {
            try {
              chrome.tabs.query({ active: true, windowId: chosen.windowId }, (activeTabs) => {
                void (chrome.runtime && chrome.runtime.lastError);
                const t = Array.isArray(activeTabs) ? activeTabs[0] : null;
                resTab(Boolean(
                  t &&
                  t.id === chosen.id &&
                  typeof t.url === 'string' &&
                  GHMapProviders.isSupportedMapUrl(t.url)
                ));
              });
            } catch (_) {
              resTab(false);
            }
          });

          const maskApplied = await applyPrivacyMask();
          if (!maskApplied) {
            await removePrivacyMask();
            resolve({ ok: false, reason: 'privacy_mask_failed' });
            return;
          }
          try {
            if (!(await isChosenTabStillActive())) {
              resolve({ ok: false, reason: 'active_tab_changed' });
              return;
            }
            const dataUrl = await new Promise((resCap) => {
              chrome.tabs.captureVisibleTab(chosen.windowId, { format: 'png' }, (url) => {
                const capErr = chrome.runtime && chrome.runtime.lastError;
                if (capErr || !url || typeof url !== 'string' || !url.startsWith('data:image/png;base64,')) {
                  resCap(null);
                  return;
                }
                resCap(url);
              });
            });
            if (!(await isChosenTabStillActive())) {
              resolve({ ok: false, reason: 'active_tab_changed' });
              return;
            }
            if (dataUrl) {
              resolve({ ok: true, dataUrl });
            } else {
              resolve({ ok: false, reason: 'capture_failed' });
            }
          } finally {
            await removePrivacyMask();
          }
        };

        pickTab().catch(() => resolve({ ok: false, reason: 'capture_exception' }));
      });
    } catch (e) {
      resolve({ ok: false, reason: 'capture_exception' });
    }
  });
}

async function attachHoYoLABViewportToBundle(folderName) {
  if (!folderName || typeof folderName !== 'string' || !folderName.startsWith('diag_')) {
    return { ok: false, skipped: true };
  }
  const cap = await captureHoYoLABMapViewport();
  if (!cap || !cap.ok || !cap.dataUrl) {
    return { ok: false, reason: (cap && cap.reason) || 'capture_skipped' };
  }
  return fetchApi(
    '/attach_diagnostic_browser',
    'POST',
    { folder_name: folderName, png_base64: cap.dataUrl },
    25000
  );
}

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || typeof msg !== 'object') return false;
  const trustedExt = isTrustedExtensionPageSender(sender);

  if (msg.kind === 'GET_BROWSER_INSTANCE_ID') {
    if (!trustedExt) {
      sendResponse({ ok: false, error: 'Forbidden' });
      return false;
    }
    sendResponse({ ok: true, browserInstanceId: BROWSER_INSTANCE_ID });
    return false;
  }

  if (msg.kind === 'GET_I18N_BUNDLES') {
    loadI18nBundlesInSw().then((bundles) => {
      sendResponse({ ok: true, bundles });
    });
    return true;
  }

  if (msg.kind === 'API_REQUEST') {
    const path = typeof msg.path === 'string' ? msg.path : '';
    if (!path.startsWith('/')) {
      sendResponse({ ok: false, status: 0, data: null, error: 'Invalid API path' });
      return false;
    }
    const method = String(msg.method || 'GET').toUpperCase();
    if (!trustedExt && !isAllowedMapTabApiRequest(path, method, msg.body)) {
      sendResponse({ ok: false, status: 403, data: null, error: 'Forbidden API route from web tab' });
      return false;
    }
    let requestBody = msg.body;
    const senderTab = (sender && sender.tab) ? sender.tab : null;
    const senderTabId = (senderTab && typeof senderTab.id === 'number') ? senderTab.id : null;
    const senderActive = Boolean(senderTab && senderTab.active);

    if (!trustedExt) {
      if (
        path === '/plan_tsp_route' &&
        requestBody &&
        typeof requestBody === 'object' &&
        Array.isArray(requestBody.pins) &&
        requestBody.pins.length > 1000
      ) {
        sendResponse({ ok: false, status: 400, data: null, error: 'Too many pins for /plan_tsp_route (max 1000)' });
        return false;
      }

      const primaryId = resolvePrimaryMapTabId();
      if (senderTabId !== null) {
        const isSecondaryInactive = ports.size > 1 && primaryId !== null && senderTabId !== primaryId && !senderActive;
        if (
          isSecondaryInactive &&
          (
            path === '/open_diagnostics' ||
            path === '/save_diagnostic_note' ||
            path === '/plan_tsp_route' ||
            path === '/cross_map_export' ||
            path === '/nav_command' ||
            (path === '/route' && method === 'POST')
          )
        ) {
          sendResponse({ ok: false, status: 403, data: null, error: 'Secondary inactive map tab cannot execute this action' });
          return false;
        }
        if (path === '/nav_command' && (senderActive || primaryId === null || senderTabId === primaryId)) {
          setPrimaryMapTab(senderTabId, false);
        } else if (
          ports.size > 1 &&
          (path === '/nearby_pins' || path === '/lan_pins' || path === '/report_state') &&
          primaryId !== null &&
          senderTabId !== primaryId
        ) {
          sendResponse({ ok: true, status: 200, data: { ok: true, ignored_secondary_tab: true } });
          return false;
        }

        if (
          path === '/tab_visibility' ||
          path === '/nearby_pins' ||
          path === '/lan_pins' ||
          path === '/report_state' ||
          path === '/nav_command' ||
          (path === '/route' && method === 'POST')
        ) {
          const authTabId = getAuthoritativeTabId(senderTabId);
          const authProvider = (typeof senderTab.url === 'string' && GHMapProviders.detectProviderFromUrl(senderTab.url)) || 'hoyolab';
          const senderFocused =
            senderActive && (focusedWindowId === null || senderTab.windowId === focusedWindowId);
          const cloned = (requestBody && typeof requestBody === 'object' && !Array.isArray(requestBody))
            ? { ...requestBody }
            : {};
          if (authTabId) cloned.tab_id = authTabId;
          cloned.provider_id = authProvider;
          if (!senderActive || !senderFocused) {
            if ('visible' in cloned || path === '/tab_visibility') cloned.visible = senderActive;
            cloned.tab_visible = senderActive;
            cloned.focused = false;
            cloned.tab_focused = false;
            cloned.user_initiated = false;
            if (path === '/nav_command') cloned.auto_switch = false;
            if (path === '/tab_visibility') cloned.interacted = false;
          }
          requestBody = cloned;
        }
      }
    }
    const routeAction = (
      path === '/route' &&
      requestBody &&
      typeof requestBody === 'object' &&
      typeof requestBody.action === 'string'
    )
      ? requestBody.action.trim().toLowerCase()
      : '';
    const timeoutMs = (
      path.startsWith('/cross_map_import_preview') ||
      routeAction === 'community_download' ||
      routeAction === 'community_catalog' ||
      routeAction === 'import_multi'
    )
      ? 120000
      : ((path.startsWith('/cross_map_export') || routeAction === 'build_from_pins')
          ? 30000
          : ((path.startsWith('/trigger_diagnostic') || path.startsWith('/attach_diagnostic_browser'))
              ? 25000
              : (path.startsWith('/app_update') || path.startsWith('/cross_map_import_history') || path.startsWith('/wish_url') ? 25000 : 12000)));
    const extraHeaders = trustedExt ? null : { 'X-GH-Caller-Tier': 'map-tab' };
    fetchApi(path, method, requestBody, timeoutMs, extraHeaders).then((result) => {
      sendResponse(result);
      if (!trustedExt && path === '/route' && method === 'GET' && pendingRouteDrawerHint) {
        if (Date.now() - pendingRouteDrawerHint.ts > ROUTE_DRAWER_HINT_TTL_MS) {
          pendingRouteDrawerHint = null;
        } else if (result && result.ok && result.data && result.data.active) {
          const hint = pendingRouteDrawerHint;
          pendingRouteDrawerHint = null;
          const targetPort = (senderTabId !== null ? getConnectedPortForTab(senderTabId) : null)
            || Array.from(ports)[0]
            || null;
          if (targetPort) {
            try {
              targetPort.postMessage({
                kind: 'SERVER_EVENT',
                data: {
                  ...hint.payload,
                  type: 'GH_CMD_ROUTE_IMPORT',
                  _local_cmd: true
                }
              });
            } catch (e) {}
          }
        }
      }
    });
    return true;
  }

  if (msg.kind === 'PAIMON_CACHE_STATUS') {
    const trustedPaimon = isTrustedPaimonImportSender(sender);
    if (!trustedExt && !trustedPaimon) {
      sendResponse({ ok: false, error: 'Forbidden' });
      return false;
    }
    const serverHint = typeof msg.serverHint === 'string' ? msg.serverHint : 'auto';
    fetchApi('/wish_url', 'POST', { action: 'status', server_hint: serverHint }, 8000).then((res) => {
      if (!res || res.status === 0) {
        sendResponse({ ok: false, engineOffline: true, game_found: false, cache_found: false });
        return;
      }
      const d = (res.data && typeof res.data === 'object') ? res.data : {};
      sendResponse({
        ok: Boolean(res.ok && d.ok),
        engineOffline: false,
        game_found: Boolean(d.game_found),
        cache_found: Boolean(d.cache_found),
        cache_age_secs: typeof d.cache_age_secs === 'number' ? d.cache_age_secs : null,
        edition: typeof d.edition === 'string' ? d.edition : null,
        game_running: Boolean(d.game_running)
      });
    });
    return true;
  }

  if (msg.kind === 'PAIMON_ONE_TAP_IMPORT') {
    const trustedPaimon = isTrustedPaimonImportSender(sender);
    if (!trustedExt && !trustedPaimon) {
      sendResponse({ ok: false, error: 'Forbidden' });
      return false;
    }
    const fromInPage = !trustedExt && trustedPaimon;
    const preferredTabId = fromInPage && sender.tab && typeof sender.tab.id === 'number' ? sender.tab.id : null;
    const serverHint = typeof msg.serverHint === 'string' ? msg.serverHint : 'auto';
    const autoSave = Boolean(msg.autoSave);

    (async () => {
      const extRes = await fetchApi('/wish_url', 'POST', { action: 'extract', server_hint: serverHint }, 25000);
      if (!extRes || extRes.status === 0) {
        return { ok: false, engineOffline: true, error_code: 'engine_offline' };
      }
      const d = (extRes.data && typeof extRes.data === 'object') ? extRes.data : {};
      if (!extRes.ok || !d.ok || typeof d.url !== 'string' || !d.url.startsWith('https://')) {
        return {
          ok: false,
          error_code: typeof d.error_code === 'string' ? d.error_code : 'no_wish_url',
          game_running: Boolean(d.game_running),
          cache_found: Boolean(d.cache_found),
          cache_age_secs: typeof d.cache_age_secs === 'number' ? d.cache_age_secs : null
        };
      }

      const wishUrl = d.url;
      const targetServer = typeof d.paimon_server === 'string' && d.paimon_server ? d.paimon_server : 'Asia';

      const tab = await findOrOpenPaimonTab(PAIMON_IMPORT_URL, preferredTabId);
      if (!tab || typeof tab.id !== 'number') {
        return { ok: false, error_code: 'tab_open_failed' };
      }
      const loadedTab = await waitForTabComplete(tab.id, 15000);
      const finalUrl = (loadedTab && loadedTab.url) || tab.url || '';
      if (!isPaimonImportUrl(finalUrl)) {
        return { ok: false, error_code: 'unexpected_tab_url' };
      }

      const execTarget = { tabId: tab.id, frameIds: [0] };
      const results = await EXT.scripting.executeScript({
        target: execTarget,
        world: 'ISOLATED',
        func: automatePaimonImportOnPage,
        args: [wishUrl, targetServer, autoSave, 'https://paimon.moe']
      });
      const out = results && results[0] && results[0].result;
      if (!out || !out.ok) {
        return {
          ok: false,
          error_code: (out && out.error_code) || 'page_automate_failed',
          paimon_server: targetServer
        };
      }
      return {
        ok: true,
        stage: out.stage || 'importing',
        paimon_server: targetServer,
        auto_save: autoSave,
        tabId: tab.id
      };
    })().then(sendResponse).catch((err) => {
      sendResponse({ ok: false, error: (err && err.message) || 'Paimon import failed', error_code: 'internal_error' });
    });
    return true;
  }

  if (!trustedExt) {
    sendResponse({ ok: false, error: 'Forbidden message from web tab' });
    return false;
  }

  if (msg.kind === 'PAIMON_COPY_WISH_URL') {
    const serverHint = typeof msg.serverHint === 'string' ? msg.serverHint : 'auto';
    fetchApi('/wish_url', 'POST', { action: 'extract', server_hint: serverHint }, 25000).then((res) => {
      if (!res || res.status === 0) {
        sendResponse({ ok: false, engineOffline: true, error_code: 'engine_offline' });
        return;
      }
      const d = (res.data && typeof res.data === 'object') ? res.data : {};
      if (!res.ok || !d.ok || typeof d.url !== 'string') {
        sendResponse({
          ok: false,
          error_code: typeof d.error_code === 'string' ? d.error_code : 'no_wish_url',
          game_running: Boolean(d.game_running),
          cache_found: Boolean(d.cache_found),
          cache_age_secs: typeof d.cache_age_secs === 'number' ? d.cache_age_secs : null
        });
        return;
      }
      sendResponse({
        ok: true,
        url: d.url,
        region: typeof d.region === 'string' ? d.region : null,
        paimon_server: typeof d.paimon_server === 'string' ? d.paimon_server : 'Asia',
        cache_age_secs: typeof d.cache_age_secs === 'number' ? d.cache_age_secs : null,
        game_running: Boolean(d.game_running)
      });
    });
    return true;
  }

  if (msg.kind === 'OPEN_PAIMON_PAGE') {
    const reqPath = typeof msg.path === 'string' ? msg.path.trim() : '/wish';
    const safePath = PAIMON_ALLOWED_PATHS.has(reqPath) ? reqPath : '/wish';
    const targetUrl = `https://paimon.moe${safePath}`;
    findOrOpenPaimonTab(targetUrl, null).then((tab) => {
      sendResponse(tab && typeof tab.id === 'number' ? { ok: true, tabId: tab.id } : { ok: false });
    }).catch((err) => {
      sendResponse({ ok: false, error: (err && err.message) || 'Failed to open Paimon.moe' });
    });
    return true;
  }

  if (msg.kind === 'TRIGGER_DIAGNOSTIC_FLOW') {
    (async () => {
      const includeBrowser = msg.includeBrowserCapture !== false;
      const cap = includeBrowser
        ? await captureHoYoLABMapViewport()
        : { ok: false, reason: 'disabled_by_user' };
      const extInfo = getSanitizedExtensionInfo({
        compact_ui_enabled: Boolean(msg.compactUiEnabled),
        lang: msg.lang
      });
      const payload = {
        source: 'extension_popup',
        note: typeof msg.note === 'string' ? msg.note : '',
        category: typeof msg.category === 'string' ? msg.category : '',
        extension_info: extInfo
      };
      if (cap && cap.ok && cap.dataUrl) {
        payload.browser_png_base64 = cap.dataUrl;
      }
      const res = await fetchApi('/trigger_diagnostic', 'POST', payload, 25000);
      return {
        ...res,
        browserCaptured: Boolean(cap && cap.ok),
        browserCaptureSkippedReason: (cap && !cap.ok) ? (cap.reason || null) : null
      };
    })().then(sendResponse);
    return true;
  }

  if (msg.kind === 'GH_CMD_PLAN_TSP') {
    forwardCommandToMapTab('GH_CMD_PLAN_TSP', msg.payload || {}, false).then(sendResponse);
    return true;
  }

  if (msg.kind === 'GH_CMD_CLEAR_TSP') {
    forwardCommandToMapTab('GH_CMD_CLEAR_TSP', msg.payload || {}, true).then(sendResponse);
    return true;
  }

  if (msg.kind === 'GH_CMD_EXPORT_PINS') {
    const targetFormat = typeof msg.targetFormat === 'string' ? msg.targetFormat : 'canonical';
    forwardCommandToMapTab('GH_CMD_EXPORT_PINS', { targetFormat }, false, { requiredProvider: 'hoyolab' }).then(sendResponse);
    return true;
  }

  if (msg.kind === 'OPEN_IMPORTER_TAB') {
    const targetUrl = chrome.runtime.getURL('importer.html');
    chrome.tabs.query({ url: targetUrl }, (tabs) => {
      void chrome.runtime.lastError;
      const existing = Array.isArray(tabs) && tabs.length > 0 ? tabs[0] : null;
      if (existing && typeof existing.id === 'number') {
        chrome.windows.update(existing.windowId, { focused: true }, () => {
          void chrome.runtime.lastError;
          chrome.tabs.update(existing.id, { active: true }, () => {
            const err = chrome.runtime.lastError;
            sendResponse(err ? { ok: false, error: err.message } : { ok: true, tabId: existing.id, created: false });
          });
        });
      } else {
        chrome.tabs.create({ url: targetUrl, active: true }, (created) => {
          const err = chrome.runtime.lastError;
          sendResponse(err ? { ok: false, error: err.message } : { ok: true, tabId: created ? created.id : null, created: true });
        });
      }
    });
    return true;
  }

  if (msg.kind === 'OPEN_ROUTE_HUB') {
    const targetUrl = chrome.runtime.getURL('routes.html');
    chrome.tabs.query({ url: targetUrl }, (tabs) => {
      void chrome.runtime.lastError;
      const existing = Array.isArray(tabs) && tabs.length > 0 ? tabs[0] : null;
      if (existing && typeof existing.id === 'number') {
        chrome.windows.update(existing.windowId, { focused: true }, () => {
          void chrome.runtime.lastError;
          chrome.tabs.update(existing.id, { active: true }, () => {
            const err = chrome.runtime.lastError;
            sendResponse(err ? { ok: false, error: err.message } : { ok: true, tabId: existing.id, created: false });
          });
        });
      } else {
        chrome.tabs.create({ url: targetUrl, active: true }, (created) => {
          const err = chrome.runtime.lastError;
          sendResponse(err ? { ok: false, error: err.message } : { ok: true, tabId: created ? created.id : null, created: true });
        });
      }
    });
    return true;
  }

  if (msg.kind === 'READ_MAP_TAB_PINS') {
    (async () => {
      const reqProv = typeof msg.provider === 'string' ? msg.provider.trim().toLowerCase() : 'auto';
      const reqMode = typeof msg.mode === 'string' && msg.mode.trim().toLowerCase() === 'custom'
        ? 'custom'
        : 'visible';
      const urlGroups = {
        hoyolab: ['https://act.hoyolab.com/ys/app/interactive-map/*'],
        appsample: ['https://genshin-impact-map.appsample.com/*'],
        kongying: ['https://v3.yuanshen.site/*', 'https://yuanshen.site/*']
      };
      const patterns = Object.prototype.hasOwnProperty.call(urlGroups, reqProv)
        ? urlGroups[reqProv]
        : [...urlGroups.hoyolab, ...urlGroups.appsample, ...urlGroups.kongying];
      const tabs = await new Promise((res) => {
        chrome.tabs.query({ url: patterns }, (list) => {
          void chrome.runtime.lastError;
          res(Array.isArray(list) ? list : []);
        });
      });
      if (tabs.length === 0) {
        return { ok: false, noTab: true, pins: [], error: 'No open supported map tab found' };
      }
      const primaryId = resolvePrimaryMapTabId();
      const tab = tabs.find((t) => t && t.active)
        || (primaryId !== null ? tabs.find((t) => t && t.id === primaryId) : null)
        || tabs[0];
      if (!tab || typeof tab.id !== 'number') {
        return { ok: false, noTab: true, pins: [], error: 'No open supported map tab found' };
      }
      const results = await EXT.scripting.executeScript({
        target: { tabId: tab.id },
        world: 'MAIN',
        args: [reqMode],
        func: async (modeArg) => {
          if (!window.__GH_BRIDGE__ || typeof window.__GH_BRIDGE__.readRoutePins !== 'function') {
            return { ok: false, pins: [], error: 'Map tab bridge not ready — reload the map tab once.' };
          }
          return await window.__GH_BRIDGE__.readRoutePins(modeArg);
        }
      });
      const payload = results && results[0] && results[0].result;
      if (!payload || typeof payload !== 'object') {
        return { ok: false, pins: [], error: 'Empty response from map tab bridge' };
      }
      return { ...payload, tabId: tab.id };
    })().then(sendResponse).catch((err) => {
      sendResponse({ ok: false, pins: [], error: (err && err.message) ? err.message : 'Failed to read pins from map tab' });
    });
    return true;
  }

  if (msg.kind === 'READ_APPSAMPLE_TAB') {
    (async () => {
      const tabs = await new Promise((res) => {
        chrome.tabs.query({ url: 'https://genshin-impact-map.appsample.com/*' }, (list) => {
          void chrome.runtime.lastError;
          res(Array.isArray(list) ? list : []);
        });
      });
      const tab = tabs.find((t) => t && t.active) || tabs[0];
      if (!tab || typeof tab.id !== 'number') {
        return { ok: false, noTab: true, error: 'No open Appsample tab found' };
      }
      const includeCatalog = Boolean(msg.includeCatalog);
      const checkOnly = Boolean(msg.checkOnly);
      const filterIds = Array.isArray(msg.filterIds)
        ? msg.filterIds
            .map((v) => Number(v))
            .filter((n) => Number.isSafeInteger(n) && n > 0)
            .slice(0, 200000)
        : null;
      const results = await EXT.scripting.executeScript({
        target: { tabId: tab.id },
        world: 'MAIN',
        args: [includeCatalog, checkOnly, filterIds],
        func: async (wantCatalog, wantCheckOnly, rawFilterIds) => {
          const toIntList = (src) => {
            const out = new Set();
            if (!src) return [];
            if (src instanceof Set) {
              for (const v of src) {
                const n = Number(v);
                if (Number.isInteger(n)) out.add(n);
              }
            } else if (Array.isArray(src)) {
              for (const v of src) {
                const n = Number(v);
                if (Number.isInteger(n)) out.add(n);
              }
            } else if (typeof src === 'object') {
              for (const [k, v] of Object.entries(src)) {
                if (v) {
                  const n = Number(k);
                  if (Number.isInteger(n)) out.add(n);
                }
              }
            }
            return Array.from(out);
          };

          const findAppContext = () => {
            const lc = document.querySelector('.leaflet-container');
            if (lc) {
              const fk = Object.keys(lc).find(
                (k) => k.startsWith('__reactFiber$') || k.startsWith('__reactInternalInstance$')
              );
              let node = fk ? lc[fk] : null;
              let depth = 0;
              while (node && depth < 25) {
                const val = node.memoizedProps && node.memoizedProps.value;
                if (val && typeof val === 'object' && val.store && val.catalog) {
                  return val;
                }
                node = node.return;
                depth += 1;
              }
            }

            const candidates = [
              document,
              document.documentElement,
              document.getElementById('__next'),
              document.getElementById('root'),
              document.body,
              ...(document.body ? Array.from(document.body.children).slice(0, 8) : [])
            ].filter(Boolean);
            const roots = [];
            for (const el of candidates) {
              for (const key of Object.keys(el)) {
                if (key.startsWith('__reactContainer$') || key.startsWith('__reactFiber$')) {
                  roots.push(el[key]);
                }
              }
            }
            if (roots.length > 0) {
              const queue = [...roots];
              const visited = new Set();
              let steps = 0;
              while (queue.length > 0 && steps < 8000) {
                const node = queue.shift();
                if (!node || typeof node !== 'object' || visited.has(node)) continue;
                visited.add(node);
                steps += 1;

                const val = node.memoizedProps && node.memoizedProps.value;
                if (val && typeof val === 'object' && val.store && val.catalog) {
                  return val;
                }
                if (node.child) queue.push(node.child);
                if (node.sibling) queue.push(node.sibling);
                if (node.return) queue.push(node.return);
              }
            }
            return null;
          };

          const appCtx = findAppContext();
          let foundIds = [];
          let sourceMode = 'none';
          const catalogAll =
            (appCtx &&
              appCtx.catalog &&
              (appCtx.catalog.allMarkers || appCtx.catalog.officialMarkers || appCtx.catalog.all)) ||
            null;

          if (appCtx && appCtx.store && typeof appCtx.store.getState === 'function') {
            try {
              const st = appCtx.store.getState();
              if (st && st.found) {
                const ids = toIntList(st.found);
                if (ids.length > 0) {
                  foundIds = ids;
                  sourceMode = 'react_fiber';
                }
              }
            } catch (e) {}
          }

          let loggedIn = false;
          let accountId = null;
          try {
            if (
              appCtx &&
              appCtx.progress &&
              appCtx.progress.deps &&
              typeof appCtx.progress.deps.ensureCloud === 'function'
            ) {
              const cloud = await appCtx.progress.deps.ensureCloud();
              const user = cloud && typeof cloud.currentUser === 'function' ? cloud.currentUser() : null;
              if (user && user.uid) {
                loggedIn = true;
                try {
                  const raw = `appsample:${String(user.uid).trim()}`;
                  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(raw));
                  const hex = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, '0')).join('');
                  accountId = `appsample:${hex.slice(0, 16)}`;
                } catch (e) {}
                if (foundIds.length === 0 && typeof cloud.loadFound === 'function') {
                  const cloudFound = await cloud.loadFound(user.uid);
                  const ids = toIntList(cloudFound);
                  if (ids.length > 0) {
                    foundIds = ids;
                    sourceMode = 'firebase_cloud';
                  }
                }
              }
            }
          } catch (e) {}

          if (foundIds.length === 0) {
            try {
              const rawLocal = localStorage.getItem('gim-local-markers');
              if (rawLocal) {
                const parsed = JSON.parse(rawLocal);
                const ids = toIntList(parsed && (parsed.found || parsed.ids || parsed));
                if (ids.length > 0) {
                  foundIds = ids;
                  sourceMode = 'local_storage';
                }
              }
            } catch (e) {}
          }

          const catalogReady = Boolean(Array.isArray(catalogAll) && catalogAll.length > 0);
          if (wantCheckOnly) {
            return {
              ok: true,
              loggedIn,
              accountId,
              sourceMode,
              foundCount: foundIds.length,
              foundIds,
              catalogReady
            };
          }

          const foundSet = new Set(foundIds);
          const filterSet = Array.isArray(rawFilterIds)
            ? new Set(rawFilterIds.map((v) => Number(v)).filter((n) => Number.isSafeInteger(n) && n > 0))
            : null;
          const minLevel =
            Number(
              appCtx &&
                appCtx.data &&
                appCtx.data.config &&
                appCtx.data.config.rules &&
                appCtx.data.config.rules.progressMinLevel
            ) || 5;

          const readMarker = (m) => {
            if (!m || typeof m !== 'object') return null;
            const id = Number(m.id);
            if (!Number.isInteger(id)) return null;
            const typeStr = String(m.type || '');
            const level = Number(m.level ?? 0) || 0;
            const include = filterSet
              ? filterSet.has(id) || typeStr === 'o3'
              : wantCatalog
                ? foundSet.has(id) || typeStr === 'o3' || level >= minLevel
                : foundSet.has(id) || typeStr === 'o3';
            if (!include) return null;
            const lng = Number(m.lng !== undefined ? m.lng : m.position ? m.position.x : NaN);
            const lat = Number(m.lat !== undefined ? m.lat : m.position ? m.position.y : NaN);
            if (!Number.isFinite(lng) || !Number.isFinite(lat)) return null;
            const rawMid = Number(m.mapId ?? m.mid ?? m.map_id ?? m.map ?? 2);
            const mid = Number.isInteger(rawMid) && rawMid > 0 ? rawMid : 2;
            let meta = String(m.meta || '');
            if (!meta && m.layer && typeof m.layer === 'object') {
              const gid = Number(m.layer.groupId || 0);
              const fid = Number(m.layer.floorId || 0);
              if (gid > 0 || fid > 0) {
                meta = `l=0|${gid}|${fid}`;
              }
            }
            return { id, type: typeStr, mid, level, lng, lat, meta };
          };

          if (wantCatalog && !filterSet) {
            const colId = [];
            const colType = [];
            const colMid = [];
            const colLevel = [];
            const colLng = [];
            const colLat = [];
            const colMeta = [];
            if (Array.isArray(catalogAll)) {
              for (const m of catalogAll) {
                const row = readMarker(m);
                if (!row) continue;
                colId.push(row.id);
                colType.push(row.type);
                colMid.push(row.mid);
                colLevel.push(row.level);
                colLng.push(row.lng);
                colLat.push(row.lat);
                colMeta.push(row.meta);
              }
            }
            return {
              ok: true,
              loggedIn,
              sourceMode,
              catalogReady,
              foundCount: foundIds.length,
              catalogCount: colId.length,
              foundIds,
              markers: {
                encoding: { delta: [] },
                data: {
                  id: colId,
                  type: colType,
                  mid: colMid,
                  level: colLevel,
                  lng: colLng,
                  lat: colLat,
                  meta: colMeta
                }
              }
            };
          }

          const markers = [];
          if (Array.isArray(catalogAll)) {
            for (const m of catalogAll) {
              const row = readMarker(m);
              if (row) markers.push(row);
            }
          }

          return {
            ok: true,
            loggedIn,
            sourceMode,
            catalogReady,
            foundCount: foundIds.length,
            catalogCount: markers.length,
            foundIds,
            markers
          };
        }
      });
      const payload = results && results[0] && results[0].result;
      if (!payload || !payload.ok) {
        return { ok: false, error: 'Failed to inspect Appsample tab state' };
      }
      return { ...payload, tabId: tab.id };
    })().then(sendResponse).catch((err) => {
      sendResponse({ ok: false, error: (err && err.message) ? err.message : 'Appsample tab read failed' });
    });
    return true;
  }

  if (msg.kind === 'READ_KONGYING_TAB') {
    (async () => {
      const tabs = await new Promise((res) => {
        chrome.tabs.query({ url: ['https://v3.yuanshen.site/*', 'https://yuanshen.site/*'] }, (list) => {
          void chrome.runtime.lastError;
          res(Array.isArray(list) ? list : []);
        });
      });
      const tab = tabs.find((t) => t && t.active) || tabs[0];
      if (!tab || typeof tab.id !== 'number') {
        return { ok: false, noTab: true, error: 'No open Kongying Tavern tab found' };
      }
      const results = await EXT.scripting.executeScript({
        target: { tabId: tab.id },
        world: 'MAIN',
        func: () => {
          const out = new Set();
          const ingest = (raw) => {
            if (!raw) return;
            try {
              const parsed = typeof raw === 'string' ? JSON.parse(raw) : raw;
              const arr = Array.isArray(parsed)
                ? parsed
                : (parsed && Array.isArray(parsed.Data_KYJG) ? parsed.Data_KYJG : Object.keys(parsed || {}));
              for (const item of arr) {
                const n = Number(item);
                if (Number.isInteger(n) && n > 0) out.add(n);
              }
            } catch (e) {}
          };
          try {
            ingest(localStorage.getItem('marked_layers'));
            if (out.size === 0) ingest(localStorage.getItem('Data_KYJG'));
          } catch (e) {}
          const ids = Array.from(out).sort((a, b) => a - b);
          return { ok: true, count: ids.length, ids };
        }
      });
      const payload = results && results[0] && results[0].result;
      if (!payload || !payload.ok) {
        return { ok: false, error: 'Failed to read Kongying Tavern tab' };
      }
      return { ...payload, tabId: tab.id };
    })().then(sendResponse).catch((err) => {
      sendResponse({ ok: false, error: (err && err.message) ? err.message : 'Kongying tab read failed' });
    });
    return true;
  }

  if (msg.kind === 'APPSAMPLE_BATCH_MARK') {
    (async () => {
      const tabs = await new Promise((res) => {
        chrome.tabs.query({ url: 'https://genshin-impact-map.appsample.com/*' }, (list) => {
          void chrome.runtime.lastError;
          res(Array.isArray(list) ? list : []);
        });
      });
      const hasPinnedTabId = typeof msg.tabId === 'number';
      const tab = hasPinnedTabId
        ? tabs.find((t) => t && t.id === msg.tabId)
        : (tabs.find((t) => t && t.active) || tabs[0]);
      if (!tab || typeof tab.id !== 'number') {
        return { ok: false, noTab: true, error: hasPinnedTabId ? 'tab_closed' : 'Appsample tab was closed' };
      }
      const markerIds = Array.isArray(msg.markerIds)
        ? Array.from(
            new Set(
              msg.markerIds.map((x) => Number(x)).filter((x) => Number.isInteger(x) && x > 0)
            )
          )
        : [];
      const isDelete = Boolean(msg.isDelete);
      const expectedAccountId = typeof msg.expectedAccountId === 'string' && msg.expectedAccountId.trim()
        ? msg.expectedAccountId.trim()
        : null;
      if (markerIds.length === 0) {
        return { ok: true, appliedCount: 0 };
      }
      const results = await EXT.scripting.executeScript({
        target: { tabId: tab.id },
        world: 'MAIN',
        args: [markerIds, isDelete, expectedAccountId],
        func: async (ids, del, expectedAcct) => {
          const findAppContext = () => {
            const lc = document.querySelector('.leaflet-container');
            if (lc) {
              const fk = Object.keys(lc).find(
                (k) => k.startsWith('__reactFiber$') || k.startsWith('__reactInternalInstance$')
              );
              let node = fk ? lc[fk] : null;
              let depth = 0;
              while (node && depth < 25) {
                const val = node.memoizedProps && node.memoizedProps.value;
                if (val && typeof val === 'object' && val.progress && val.progress.deps) {
                  return val;
                }
                node = node.return;
                depth += 1;
              }
            }
            const candidates = [
              document,
              document.documentElement,
              document.getElementById('__next'),
              document.getElementById('root'),
              document.body,
              ...(document.body ? Array.from(document.body.children).slice(0, 8) : [])
            ].filter(Boolean);
            for (const el of candidates) {
              for (const key of Object.keys(el)) {
                if (!key.startsWith('__reactContainer$') && !key.startsWith('__reactFiber$')) {
                  continue;
                }
                const queue = [el[key]];
                const visited = new Set();
                let steps = 0;
                while (queue.length > 0 && steps < 8000) {
                  const node = queue.shift();
                  if (!node || typeof node !== 'object' || visited.has(node)) continue;
                  visited.add(node);
                  steps += 1;
                  const val = node.memoizedProps && node.memoizedProps.value;
                  if (val && typeof val === 'object' && val.progress && val.progress.deps) {
                    return val;
                  }
                  if (node.child) queue.push(node.child);
                  if (node.sibling) queue.push(node.sibling);
                  if (node.return) queue.push(node.return);
                }
              }
            }
            return null;
          };

          const appCtx = findAppContext();
          if (
            !appCtx ||
            !appCtx.progress ||
            !appCtx.progress.deps ||
            typeof appCtx.progress.deps.ensureCloud !== 'function'
          ) {
            return { ok: false, error: 'Appsample progress API not ready on tab' };
          }
          const cloud = await appCtx.progress.deps.ensureCloud();
          const user = cloud && typeof cloud.currentUser === 'function' ? cloud.currentUser() : null;
          if (!user || !user.uid) {
            return {
              ok: false,
              authRequired: true,
              error: 'Please sign in on the Appsample tab first'
            };
          }
          if (expectedAcct) {
            let curAcct = null;
            try {
              const raw = `appsample:${String(user.uid).trim()}`;
              const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(raw));
              const hex = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, '0')).join('');
              curAcct = `appsample:${hex.slice(0, 16)}`;
            } catch (e) {}
            if (!curAcct || curAcct !== expectedAcct) {
              return { ok: false, error: 'account_mismatch' };
            }
          }
          const existing = typeof cloud.loadFound === 'function' ? await cloud.loadFound(user.uid) : [];
          const nextSet = new Set(Array.from(existing || [], (x) => String(x)));
          const idStrings = ids.map(String);
          let writableIds = idStrings;
          let skippedUnmarkable = 0;
          if (!del && appCtx.catalog) {
            const getMarker = typeof appCtx.catalog.get === 'function'
              ? (id) => appCtx.catalog.get(id)
              : (Array.isArray(appCtx.catalog.allMarkers)
                  ? (id) => appCtx.catalog.allMarkers.find((it) => it && String(it.id) === id)
                  : (Array.isArray(appCtx.catalog.all)
                      ? (id) => appCtx.catalog.all.find((it) => it && String(it.id) === id)
                      : null));
            const cfg = (appCtx.data && appCtx.data.config) || (appCtx.catalog && appCtx.catalog.config) || {};
            const minLevel = Number.isFinite(Number(cfg.rules && cfg.rules.progressMinLevel))
              ? Number(cfg.rules.progressMinLevel)
              : 5;
            const canMarkId = (id) => {
              if (!getMarker) return true;
              const m = getMarker(id);
              if (!m || typeof m !== 'object') return false;
              if (typeof appCtx.progress.canMarkFound === 'function') {
                try {
                  return Boolean(appCtx.progress.canMarkFound(m));
                } catch (e) {}
              }
              if (cfg.features && cfg.features.progress === false) return false;
              const level = Number(m.level);
              return Number.isFinite(level) && level >= minLevel;
            };
            writableIds = idStrings.filter(canMarkId);
            skippedUnmarkable = idStrings.length - writableIds.length;
          }
          if (!del && writableIds.length === 0) {
            return { ok: true, appliedCount: 0, skippedUnmarkable, totalFound: nextSet.size };
          }
          for (const s of writableIds) {
            if (del) nextSet.delete(s);
            else nextSet.add(s);
          }
          if (typeof cloud.replaceFound !== 'function') {
            return { ok: false, error: 'Appsample replaceFound API unavailable' };
          }
          await cloud.replaceFound(user.uid, Array.from(nextSet));

          if (del) {
            try {
              const rawLocal = localStorage.getItem('gim-local-markers');
              if (rawLocal) {
                const parsed = JSON.parse(rawLocal);
                const delSet = new Set(idStrings);
                if (Array.isArray(parsed)) {
                  localStorage.setItem(
                    'gim-local-markers',
                    JSON.stringify(parsed.filter((v) => !delSet.has(String(v))))
                  );
                } else if (parsed && Array.isArray(parsed.found)) {
                  parsed.found = parsed.found.filter((v) => !delSet.has(String(v)));
                  localStorage.setItem('gim-local-markers', JSON.stringify(parsed));
                }
              }
            } catch (e) {}
          }

          if (typeof appCtx.progress.applyFound === 'function') {
            appCtx.progress.applyFound(writableIds, !del);
          }
          return { ok: true, appliedCount: writableIds.length, skippedUnmarkable, totalFound: nextSet.size };
        }
      });
      const payload = results && results[0] && results[0].result;
      return payload || { ok: false, error: 'Appsample batch write failed' };
    })().then(sendResponse).catch((err) => {
      sendResponse({ ok: false, error: (err && err.message) ? err.message : 'Appsample batch failed' });
    });
    return true;
  }

  if (msg.kind === 'KONGYING_BATCH_MARK') {
    (async () => {
      const tabs = await new Promise((res) => {
        chrome.tabs.query({ url: ['https://v3.yuanshen.site/*', 'https://yuanshen.site/*'] }, (list) => {
          void chrome.runtime.lastError;
          res(Array.isArray(list) ? list : []);
        });
      });
      const hasPinnedTabId = typeof msg.tabId === 'number';
      const tab = hasPinnedTabId
        ? tabs.find((t) => t && t.id === msg.tabId)
        : (tabs.find((t) => t && t.active) || tabs[0]);
      if (!tab || typeof tab.id !== 'number') {
        return { ok: false, noTab: true, error: hasPinnedTabId ? 'tab_closed' : 'Kongying Tavern tab was closed' };
      }
      const markerIds = Array.isArray(msg.markerIds)
        ? Array.from(
            new Set(
              msg.markerIds.map((x) => Number(x)).filter((x) => Number.isInteger(x) && x > 0)
            )
          )
        : [];
      const isDelete = Boolean(msg.isDelete);
      if (markerIds.length === 0) {
        return { ok: true, appliedCount: 0 };
      }
      const results = await EXT.scripting.executeScript({
        target: { tabId: tab.id },
        world: 'MAIN',
        args: [markerIds, isDelete],
        func: (ids, del) => {
          const set = new Set();
          try {
            const raw = localStorage.getItem('marked_layers');
            if (raw) {
              const arr = JSON.parse(raw);
              if (Array.isArray(arr)) {
                for (const item of arr) {
                  const n = Number(item);
                  if (Number.isInteger(n) && n > 0) set.add(n);
                }
              }
            }
          } catch (e) {}
          for (const id of ids) {
            if (del) set.delete(id);
            else set.add(id);
          }
          const sorted = Array.from(set).sort((a, b) => a - b);
          try {
            localStorage.setItem('marked_layers', JSON.stringify(sorted));
          } catch (e) {
            return { ok: false, error: 'Failed to persist marked_layers' };
          }
          try {
            const qapp = document.querySelector('#q-app');
            const router =
              qapp &&
              qapp.__vue_app__ &&
              qapp.__vue_app__.config &&
              qapp.__vue_app__.config.globalProperties &&
              qapp.__vue_app__.config.globalProperties.$router;
            const matched =
              router && router.currentRoute && router.currentRoute.value && router.currentRoute.value.matched;
            if (Array.isArray(matched)) {
              for (const r of matched) {
                const def = r && r.instances && r.instances.default;
                if (def && typeof def.refresh_layergroup === 'function') {
                  def.refresh_layergroup();
                  break;
                }
              }
            }
          } catch (e) {}
          return { ok: true, appliedCount: ids.length, totalMarked: sorted.length };
        }
      });
      const payload = results && results[0] && results[0].result;
      return payload || { ok: false, error: 'Kongying batch write failed' };
    })().then(sendResponse).catch((err) => {
      sendResponse({ ok: false, error: (err && err.message) ? err.message : 'Kongying batch failed' });
    });
    return true;
  }

  if (msg.kind === 'HOYOLAB_GET_MARKED') {
    (async () => {
      const tabs = await new Promise((res) => {
        chrome.tabs.query({ url: 'https://act.hoyolab.com/*' }, (list) => {
          void chrome.runtime.lastError;
          res(Array.isArray(list) ? list : []);
        });
      });
      const mapTab =
        tabs.find((t) => t && t.active && typeof t.url === 'string' && t.url.includes('/interactive-map/')) ||
        tabs.find((t) => t && typeof t.url === 'string' && t.url.includes('/interactive-map/'));
      if (!mapTab || typeof mapTab.id !== 'number') {
        return { ok: false, noTab: true, error: 'No open HoYoLAB Interactive Map tab found' };
      }
      const mapIds = Array.isArray(msg.mapIds) && msg.mapIds.length > 0
        ? msg.mapIds.map((x) => Number(x)).filter((x) => Number.isInteger(x) && x > 0)
        : [2, 7, 9, 34, 36, 37, 40];
      const results = await EXT.scripting.executeScript({
        target: { tabId: mapTab.id },
        world: 'MAIN',
        args: [mapIds],
        func: async (ids) => {
          const base = 'https://sg-public-api.hoyolab.com/common/map_user/ys_obc';
          const markedByMap = {};
          for (const mid of ids) {
            const url = `${base}/v1/map/point/mark_map_point_list?map_id=${encodeURIComponent(mid)}&app_sn=ys_obc&lang=en-us`;
            const resp = await fetch(url, {
              method: 'GET',
              credentials: 'include',
              headers: { 'x-rpc-map_version': '4.5' }
            });
            const json = await resp.json().catch(() => null);
            if (!json || json.retcode !== 0) {
              return {
                ok: false,
                loggedIn: false,
                retcode: json ? json.retcode : resp.status,
                message: (json && json.message) || `HTTP ${resp.status}`
              };
            }
            const rawList = (json.data && (json.data.list || json.data.point_list)) || [];
            const clean = [];
            for (const item of rawList) {
              const pid = Number(typeof item === 'object' && item !== null ? (item.point_id ?? item.id) : item);
              if (Number.isInteger(pid) && pid > 0) clean.push(pid);
            }
            markedByMap[String(mid)] = clean;
          }
          let accountId = null;
          try {
            const cookiePairs = (document.cookie || '').split(';');
            let rawUid = '';
            for (const key of ['ltuid_v2', 'account_id_v2', 'ltuid', 'account_id', 'ltmid_v2']) {
              const found = cookiePairs.find((p) => p.trim().startsWith(`${key}=`));
              if (found) {
                rawUid = decodeURIComponent(found.trim().slice(key.length + 1)).trim();
                if (rawUid) break;
              }
            }
            if (rawUid) {
              const digest = await crypto.subtle.digest(
                'SHA-256',
                new TextEncoder().encode(`hoyolab:${rawUid}`)
              );
              const hex = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, '0')).join('');
              accountId = `hoyolab:${hex.slice(0, 16)}`;
            }
          } catch (e) {}
          return { ok: true, loggedIn: true, accountId, markedByMap };
        }
      });
      const payload = results && results[0] && results[0].result;
      if (!payload) return { ok: false, error: 'HoYoLAB marked list query failed' };
      return { ...payload, tabId: mapTab.id };
    })().then(sendResponse).catch((err) => {
      sendResponse({ ok: false, error: (err && err.message) ? err.message : 'HoYoLAB query failed' });
    });
    return true;
  }

  if (msg.kind === 'HOYOLAB_BATCH_MARK') {
    (async () => {
      const tabs = await new Promise((res) => {
        chrome.tabs.query({ url: 'https://act.hoyolab.com/*' }, (list) => {
          void chrome.runtime.lastError;
          res(Array.isArray(list) ? list : []);
        });
      });
      const hasPinnedTabId = typeof msg.tabId === 'number';
      const mapTab = hasPinnedTabId
        ? tabs.find(
            (t) =>
              t &&
              t.id === msg.tabId &&
              typeof t.url === 'string' &&
              t.url.includes('/interactive-map/')
          )
        : (tabs.find((t) => t && t.active && typeof t.url === 'string' && t.url.includes('/interactive-map/')) ||
          tabs.find((t) => t && typeof t.url === 'string' && t.url.includes('/interactive-map/')));
      if (!mapTab || typeof mapTab.id !== 'number') {
        return { ok: false, noTab: true, error: hasPinnedTabId ? 'tab_closed' : 'HoYoLAB Interactive Map tab was closed' };
      }
      const mapId = Number(msg.mapId) || 2;
      const pointIds = Array.isArray(msg.pointIds)
        ? msg.pointIds.map((x) => Number(x)).filter((x) => Number.isInteger(x) && x > 0)
        : [];
      const isDelete = Boolean(msg.isDelete);
      const expectedAccountId = typeof msg.expectedAccountId === 'string' && msg.expectedAccountId.trim()
        ? msg.expectedAccountId.trim()
        : null;
      if (pointIds.length === 0) {
        return { ok: true, status: 200, retcode: 0, message: 'OK', ms: 0 };
      }
      const results = await EXT.scripting.executeScript({
        target: { tabId: mapTab.id },
        world: 'MAIN',
        args: [mapId, pointIds, isDelete, expectedAccountId],
        func: async (mid, ids, del, expectedAcct) => {
          if (expectedAcct) {
            let curAcct = null;
            try {
              const cookiePairs = (document.cookie || '').split(';');
              let rawUid = '';
              for (const key of ['ltuid_v2', 'account_id_v2', 'ltuid', 'account_id', 'ltmid_v2']) {
                const found = cookiePairs.find((p) => p.trim().startsWith(`${key}=`));
                if (found) {
                  rawUid = decodeURIComponent(found.trim().slice(key.length + 1)).trim();
                  if (rawUid) break;
                }
              }
              if (rawUid) {
                const digest = await crypto.subtle.digest(
                  'SHA-256',
                  new TextEncoder().encode(`hoyolab:${rawUid}`)
                );
                const hex = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, '0')).join('');
                curAcct = `hoyolab:${hex.slice(0, 16)}`;
              }
            } catch (e) {}
            if (!curAcct || curAcct !== expectedAcct) {
              return { ok: false, error: 'account_mismatch' };
            }
          }
          const t0 = performance.now();
          const resp = await fetch(
            'https://sg-public-api.hoyolab.com/common/map_user/ys_obc/v1/map/point/batch_mark_map_point?app_sn=ys_obc&lang=en-us',
            {
              method: 'POST',
              credentials: 'include',
              headers: {
                'Content-Type': 'application/json',
                'x-rpc-map_version': '4.5'
              },
              body: JSON.stringify({
                map_id: mid,
                app_sn: 'ys_obc',
                lang: 'en-us',
                list: ids.map((id) => ({ point_id: id, is_delete: del }))
              })
            }
          );
          const json = await resp.json().catch(() => null);
          const ms = Math.round(performance.now() - t0);
          const ok = resp.ok && json && json.retcode === 0;
          return {
            ok,
            status: resp.status,
            retcode: json ? json.retcode : null,
            message: (json && json.message) || `HTTP ${resp.status}`,
            ms
          };
        }
      });
      const payload = results && results[0] && results[0].result;
      return payload || { ok: false, error: 'HoYoLAB batch_mark call failed' };
    })().then(sendResponse).catch((err) => {
      sendResponse({ ok: false, error: (err && err.message) ? err.message : 'HoYoLAB batch_mark failed' });
    });
    return true;
  }

  if (msg.kind === 'HOYOLAB_REFRESH_AFTER_IMPORT') {
    (async () => {
      const tabs = await new Promise((res) => {
        chrome.tabs.query({ url: 'https://act.hoyolab.com/*' }, (list) => {
          void chrome.runtime.lastError;
          res(Array.isArray(list) ? list : []);
        });
      });
      const mapTab =
        tabs.find((t) => t && t.active && typeof t.url === 'string' && t.url.includes('/interactive-map/')) ||
        tabs.find((t) => t && typeof t.url === 'string' && t.url.includes('/interactive-map/'));
      if (!mapTab || typeof mapTab.id !== 'number') {
        return { ok: false, noTab: true };
      }
      if (msg.reload) {
        await new Promise((res) => {
          chrome.tabs.reload(mapTab.id, {}, () => {
            void chrome.runtime.lastError;
            res();
          });
        });
        return { ok: true, reloaded: true };
      }
      await EXT.scripting.executeScript({
        target: { tabId: mapTab.id },
        world: 'MAIN',
        func: () => {
          if (window.__GH_BRIDGE__ && typeof window.__GH_BRIDGE__.refreshMarkedPins === 'function') {
            window.__GH_BRIDGE__.refreshMarkedPins();
          }
        }
      });
      return { ok: true, reloaded: false };
    })().then(sendResponse).catch(() => sendResponse({ ok: false }));
    return true;
  }

  if (msg.kind === 'GH_CMD_ROUTE_EXPORT' || msg.kind === 'GH_CMD_ROUTE_CLEAR') {
    forwardCommandToMapTab(msg.kind, msg.payload || {}, msg.kind === 'GH_CMD_ROUTE_CLEAR').then(sendResponse);
    return true;
  }

  if (msg.kind === 'GH_CMD_ROUTE_IMPORT') {
    const rawPayload = (msg.payload && typeof msg.payload === 'object') ? msg.payload : {};
    const focusMapTab = Boolean(rawPayload.focusMapTab);
    const preferredProvider = (typeof rawPayload.provider === 'string' && rawPayload.provider.trim())
      ? rawPayload.provider.trim().toLowerCase()
      : null;
    const forwardPayload = { ...rawPayload };
    delete forwardPayload.focusMapTab;

    (async () => {
      const fwd = await forwardCommandToMapTab(
        'GH_CMD_ROUTE_IMPORT',
        forwardPayload,
        false,
        preferredProvider ? { preferredProvider } : {}
      );
      if (!focusMapTab) {
        sendResponse(fwd);
        return;
      }
      if (fwd && fwd.ok) {
        const focusedTabId = await focusMapTabForPort(preferredProvider);
        sendResponse({ ...fwd, focused: true, tabId: focusedTabId });
        return;
      }
      if (!fwd || fwd.noTab) {
        pendingRouteDrawerHint = {
          payload: {
            openDrawer: rawPayload.openDrawer !== false,
            fit: rawPayload.fit || 'all',
            provider: preferredProvider
          },
          ts: Date.now()
        };
        const reqProvider = preferredProvider ? GHMapProviders.getProvider(preferredProvider) : null;
        const targetUrl = (reqProvider && reqProvider.defaultUrl) ? reqProvider.defaultUrl : MAP_DEFAULT_URL;
        chrome.tabs.create({ url: targetUrl, active: true }, (created) => {
          const err = chrome.runtime && chrome.runtime.lastError;
          if (err) {
            pendingRouteDrawerHint = null;
            sendResponse({ ok: false, error: err.message || 'Failed to open map tab' });
            return;
          }
          sendResponse({
            ok: true,
            openedTab: true,
            tabId: created && typeof created.id === 'number' ? created.id : null
          });
        });
        return;
      }
      sendResponse(fwd);
    })();
    return true;
  }

  if (msg.kind === 'GH_CMD_OPEN_ROUTE_URL') {
    const rawUrl = typeof msg.url === 'string' ? msg.url.trim() : '';
    if (!rawUrl.startsWith('https://act.hoyolab.com/ys/app/interactive-map/')) {
      sendResponse({ ok: false, error: 'Invalid HoYoLAB route share URL' });
      return false;
    }
    let cleanUrl = rawUrl;
    try {
      const u = new URL(rawUrl);
      for (const k of Array.from(u.searchParams.keys())) {
        if (k.toLowerCase() === 'lang') u.searchParams.delete(k);
      }
      if (u.hash && u.hash.includes('?')) {
        const qIdx = u.hash.indexOf('?');
        const fragBase = u.hash.slice(0, qIdx);
        const params = new URLSearchParams(u.hash.slice(qIdx + 1));
        for (const k of Array.from(params.keys())) {
          if (k.toLowerCase() === 'lang') params.delete(k);
        }
        const qs = params.toString();
        u.hash = qs ? `${fragBase}?${qs}` : fragBase;
      }
      cleanUrl = u.href;
    } catch (_) {}
    try {
      chrome.tabs.query({ url: 'https://act.hoyolab.com/*' }, (tabs) => {
        void chrome.runtime.lastError;
        const mapTab = Array.isArray(tabs)
          ? (
              tabs.find((t) => t && t.active && typeof t.url === 'string' && t.url.includes('/interactive-map/')) ||
              tabs.find((t) => t && typeof t.url === 'string' && t.url.includes('/interactive-map/'))
            )
          : null;
        if (mapTab && typeof mapTab.id === 'number') {
          chrome.tabs.update(mapTab.id, { url: cleanUrl, active: true }, () => {
            void chrome.runtime.lastError;
            if (typeof mapTab.windowId === 'number') {
              chrome.windows.update(mapTab.windowId, { focused: true }, () => { void chrome.runtime.lastError; });
            }
            sendResponse({ ok: true, tabId: mapTab.id, updated: true });
          });
        } else {
          chrome.tabs.create({ url: cleanUrl, active: true }, (tab) => {
            void chrome.runtime.lastError;
            sendResponse({ ok: true, tabId: tab && tab.id ? tab.id : null, created: true });
          });
        }
      });
    } catch (err) {
      sendResponse({ ok: false, error: (err && err.message) ? err.message : 'Failed to open route URL' });
    }
    return true;
  }

  if (msg.kind === 'RECONNECT_MAP_TABS') {
    reinjectOpenMapTabs({ forceAll: true }).then(async (res) => {
      if (res.injected > 0 && ports.size === 0) {
        await sleep(220);
      }
      sendResponse({ ...res, tabCount: ports.size });
    });
    return true;
  }

  if (msg.kind === 'GET_STATE') {
    const buildStatePayload = () => {
      const prov = getConnectedProvidersSummary();
      return {
        connected,
        engineActive,
        lastStatus,
        lastSync,
        lastUpdateState,
        tabCount: ports.size,
        activeProvider: prov.activeProvider,
        providerCounts: prov.providerCounts
      };
    };
    if (ports.size === 0) {
      reinjectOpenMapTabs().then(async (res) => {
        if ((res.injected > 0 || res.reconnected > 0) && ports.size === 0) {
          await sleep(180);
        }
        sendResponse(buildStatePayload());
      });
      return true;
    }
    sendResponse(buildStatePayload());
    return false;
  }

  if (msg.kind === 'SET_ENGINE_POWER') {
    handleSetEnginePower(Boolean(msg.active)).then(sendResponse);
    return true;
  }

  if (msg.kind === 'HARD_SHUTDOWN') {
    handleHardShutdown(Boolean(msg.preferNative)).then(sendResponse);
    return true;
  }

  if (msg.kind === 'OPEN_MAP_TAB') {
    const reqProvider = typeof msg.providerId === 'string' && msg.providerId.trim()
      ? GHMapProviders.getProvider(msg.providerId)
      : null;
    const queryUrls = reqProvider ? [reqProvider.tabQueryUrl] : GHMapProviders.ALL_TAB_QUERY_URLS;
    const defaultUrl = reqProvider ? reqProvider.defaultUrl : MAP_DEFAULT_URL;
    chrome.tabs.query({ url: queryUrls }, (tabs) => {
      if (chrome.runtime.lastError) {
        sendResponse({ ok: false, error: chrome.runtime.lastError.message });
        return;
      }
      const mapTab = Array.isArray(tabs)
        ? tabs.find((t) =>
            t && typeof t.url === 'string' &&
            (reqProvider ? reqProvider.matchesUrl(t.url) : GHMapProviders.isSupportedMapUrl(t.url))
          )
        : null;
      if (mapTab && typeof mapTab.id === 'number') {
        chrome.windows.update(mapTab.windowId, { focused: true }, () => {
          void chrome.runtime.lastError;
          chrome.tabs.update(mapTab.id, { active: true }, () => {
            const err = chrome.runtime.lastError;
            sendResponse(err ? { ok: false, error: err.message } : { ok: true, created: false, tabId: mapTab.id });
          });
        });
      } else {
        chrome.tabs.create({ url: defaultUrl, active: true }, (created) => {
          const err = chrome.runtime.lastError;
          sendResponse(err ? { ok: false, error: err.message } : { ok: true, created: true, tabId: created ? created.id : null });
        });
      }
    });
    return true;
  }

  return false;
});

chrome.alarms.onAlarm.addListener((alarm) => {
  if (!alarm || alarm.name !== ALARM_NAME) return;
  if (ports.size > 0) {
    ensurePolling();
  } else {
    refreshStatusQuietly();
  }
});

chrome.runtime.onInstalled.addListener(() => {
  updateBadge(false, false);
  ensureAlarm();
  refreshStatusQuietly();
  reinjectOpenMapTabs();
});

chrome.runtime.onStartup.addListener(() => {
  updateBadge(false, false);
  ensureAlarm();
  refreshStatusQuietly();
  reinjectOpenMapTabs();
});

updateBadge(false, false);
ensureAlarm();
refreshStatusQuietly();
reinjectOpenMapTabs();
