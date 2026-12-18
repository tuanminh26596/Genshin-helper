'use strict';

(function () {
  const UNDO_STORAGE_KEY = 'gh_import_undo_history_v1';
  const BATCH_SIZE = 80;
  const BATCH_DELAY_MS = 500;
  const PERMANENT_MAP_IDS = [2, 7, 9, 34, 36, 37, 40];

  const t = (key, params) => (window.GHI18n ? window.GHI18n.t(key, params) : key);

  const $ = (id) => document.getElementById(id);

  const btnLangToggle = $('btn-lang-toggle');
  const dotEngine = $('dot-engine');
  const textEngine = $('text-engine');
  const dotSource = $('dot-source');
  const labelSource = $('label-source');
  const textSource = $('text-source');
  const dotHoyolab = $('dot-hoyolab');
  const labelTarget = $('label-target');
  const textHoyolab = $('text-hoyolab');
  const btnOpenSource = $('btn-open-source');
  const btnOpenHoyolab = $('btn-open-hoyolab');
  const btnRecheck = $('btn-recheck');

  const srcTabHoyolab = $('src-tab-hoyolab');
  const srcTabAppsample = $('src-tab-appsample');
  const srcTabKongying = $('src-tab-kongying');
  const tgtTabHoyolab = $('tgt-tab-hoyolab');
  const tgtTabAppsample = $('tgt-tab-appsample');
  const tgtTabKongying = $('tgt-tab-kongying');
  const btnSwapDirection = $('btn-swap-direction');

  const panelHoyolab = $('panel-hoyolab');
  const panelAppsample = $('panel-appsample');
  const panelKongying = $('panel-kongying');
  const btnReadHoyolab = $('btn-read-hoyolab');
  const btnReadAppsample = $('btn-read-appsample');
  const inputTravelGuideFiles = $('input-travel-guide-files');
  const btnCopyTgPath = $('btn-copy-tg-path');
  const tgLevelDbPathEl = $('tg-leveldb-path');
  const inputAppsampleFile = $('input-appsample-file');
  const btnReadKongying = $('btn-read-kongying');
  const inputKongyingFile = $('input-kongying-file');
  const sourceBanner = $('source-banner');

  const step2Title = $('step2-title');
  const previewEmpty = $('preview-empty');
  const previewLoading = $('preview-loading');
  const previewLoadingText = $('preview-loading-text');
  const previewBody = $('preview-body');
  const kpiSource = $('kpi-source');
  const kpiAlready = $('kpi-already');
  const kpiSelected = $('kpi-selected');
  const kpiUnmatched = $('kpi-unmatched');
  const categoryChips = $('category-chips');
  const chkTierExact = $('chk-tier-exact');
  const chkTierMedium = $('chk-tier-medium');
  const chkTierAmbig = $('chk-tier-ambig');
  const cntTierExact = $('cnt-tier-exact');
  const cntTierMedium = $('cnt-tier-medium');
  const cntTierAmbig = $('cnt-tier-ambig');
  const mapTableBody = $('map-table-body');

  const btnStartSync = $('btn-start-sync');
  const btnDownloadKongying = $('btn-download-kongying');
  const btnCancelSync = $('btn-cancel-sync');
  const btnReloadMap = $('btn-reload-map');
  const progressWrap = $('progress-wrap');
  const progressLabel = $('progress-label');
  const progressPct = $('progress-pct');
  const progressBar = $('progress-bar');
  const syncBanner = $('sync-banner');
  const historyList = $('history-list');

  let activeSource = 'appsample';
  let activeTarget = 'hoyolab';
  let engineOnline = false;
  let targetReady = false;
  let targetTabId = null;
  let hoyolabState = { loggedIn: false, tabId: null, accountId: null, markedByMap: {} };
  let appsampleState = { tabId: null, loggedIn: false, accountId: null, catalogReady: false, foundIds: [] };
  let kongyingState = { tabId: null, ids: [] };
  let browserInstanceId = null;
  let currentPreview = null;
  let enabledMaps = new Set();
  let syncRunning = false;
  let cancelRequested = false;

  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  function sendBg(msg) {
    return new Promise((resolve) => {
      try {
        chrome.runtime.sendMessage(msg, (res) => {
          const err = chrome.runtime.lastError;
          if (err) {
            resolve({ ok: false, error: err.message });
            return;
          }
          resolve(res || { ok: false, error: 'Empty response' });
        });
      } catch (err) {
        resolve({ ok: false, error: (err && err.message) || 'Extension error' });
      }
    });
  }

  function apiRequest(path, method = 'GET', body = null) {
    return sendBg({ kind: 'API_REQUEST', path, method, body });
  }

  function setBanner(el, text, kind = 'info') {
    if (!el) return;
    if (!text) {
      el.hidden = true;
      el.textContent = '';
      el.className = 'banner';
      return;
    }
    el.hidden = false;
    el.textContent = text;
    el.className = `banner is-${kind}`;
  }

  function updateLangToggleUi() {
    if (!btnLangToggle || !window.GHI18n) return;
    const lang = window.GHI18n.getLang();
    btnLangToggle.dataset.lang = lang;
    for (const opt of btnLangToggle.querySelectorAll('.lang-opt')) {
      opt.classList.toggle('is-active', opt.dataset.langOpt === lang);
    }
  }

  function setBtnLabel(btn, text) {
    if (!btn) return;
    const lbl = btn.querySelector('.btn-label');
    if (lbl) lbl.textContent = text;
    else btn.textContent = text;
  }

  function providerName(id) {
    if (id === 'hoyolab') return t('importer.provider.hoyolab');
    if (id === 'appsample') return t('importer.provider.appsample');
    if (id === 'kongying') return t('importer.provider.kongying');
    return String(id || '');
  }

  function providerShortName(id) {
    if (id === 'hoyolab') return t('importer.provider.hoyolab');
    if (id === 'appsample') return t('importer.provider.appsample');
    if (id === 'kongying') return t('importer.provider.kongying_short');
    return String(id || '');
  }

  function updateDirectionLabels() {
    if (labelSource) {
      labelSource.textContent = t('importer.status.source_label', {
        source: providerName(activeSource)
      });
    }
    if (labelTarget) {
      labelTarget.textContent = t('importer.status.target_label', {
        target: providerName(activeTarget)
      });
    }
    setBtnLabel(
      btnOpenSource,
      t('importer.status.open_source_btn', { source: providerShortName(activeSource) })
    );
    setBtnLabel(
      btnOpenHoyolab,
      t('importer.status.open_target_btn', { target: providerShortName(activeTarget) })
    );
    if (step2Title) {
      step2Title.textContent = t('importer.step2.title_dir', {
        source: providerName(activeSource),
        target: providerName(activeTarget)
      });
    }
  }

  function originsForProvider(provider) {
    if (provider === 'hoyolab') return ['https://act.hoyolab.com/*'];
    if (provider === 'appsample') return ['https://genshin-impact-map.appsample.com/*'];
    if (provider === 'kongying') return ['https://v3.yuanshen.site/*', 'https://yuanshen.site/*'];
    return [];
  }

  // Firefox MV3 requires calling permissions.request() synchronously inside a user gesture
  // without awaiting permissions.contains() beforehand, otherwise the gesture token expires.
  function requestOptionalOrigins(origins) {
    const unique = Array.from(new Set(Array.isArray(origins) ? origins.filter(Boolean) : []));
    if (unique.length === 0) return Promise.resolve(true);
    try {
      if (typeof browser !== 'undefined' && browser && browser.permissions && typeof browser.permissions.request === 'function') {
        return Promise.resolve(browser.permissions.request({ origins: unique }))
          .then(Boolean)
          .catch(() => false);
      }
    } catch (e) {}
    if (typeof chrome !== 'undefined' && chrome.permissions && typeof chrome.permissions.request === 'function') {
      return new Promise((res) => {
        try {
          chrome.permissions.request({ origins: unique }, (granted) => {
            void chrome.runtime.lastError;
            res(Boolean(granted));
          });
        } catch (e) {
          res(false);
        }
      });
    }
    return Promise.resolve(true);
  }

  async function checkProviderStatus(provider, role = 'target') {
    if (provider === 'hoyolab') {
      const mkRes = await sendBg({ kind: 'HOYOLAB_GET_MARKED', mapIds: PERMANENT_MAP_IDS });
      if (mkRes && mkRes.ok && mkRes.loggedIn) {
        const markedByMap = mkRes.markedByMap || {};
        const totalExisting = Object.values(markedByMap).reduce(
          (sum, arr) => sum + (Array.isArray(arr) ? arr.length : 0),
          0
        );
        hoyolabState = {
          loggedIn: true,
          tabId: mkRes.tabId || null,
          accountId: mkRes.accountId || null,
          markedByMap
        };
        return {
          ready: true,
          dot: 'is-ok',
          tabId: hoyolabState.tabId,
          text: t('importer.status.hoyolab_ready', { count: totalExisting })
        };
      }
      hoyolabState = { loggedIn: false, tabId: null, accountId: null, markedByMap: {} };
      return {
        ready: false,
        dot: 'is-err',
        tabId: null,
        text: (mkRes && mkRes.noTab)
          ? t('importer.status.hoyolab_no_tab')
          : t('importer.status.hoyolab_need_login')
      };
    }

    if (provider === 'appsample') {
      const asRes = await sendBg({ kind: 'READ_APPSAMPLE_TAB', checkOnly: true });
      if (!asRes || !asRes.ok) {
        appsampleState = { tabId: null, loggedIn: false, accountId: null, catalogReady: false, foundIds: [] };
        return {
          ready: false,
          dot: role === 'source' ? 'is-warn' : 'is-err',
          tabId: null,
          text: t('importer.status.appsample_no_tab')
        };
      }
      appsampleState = {
        tabId: asRes.tabId || null,
        loggedIn: Boolean(asRes.loggedIn),
        accountId: asRes.accountId || null,
        catalogReady: Boolean(asRes.catalogReady),
        foundIds: Array.isArray(asRes.foundIds) ? asRes.foundIds : []
      };
      if (!appsampleState.catalogReady) {
        return {
          ready: false,
          dot: 'is-warn',
          tabId: appsampleState.tabId,
          text: t('importer.status.appsample_loading')
        };
      }
      if (role === 'source') {
        return {
          ready: true,
          dot: 'is-ok',
          tabId: appsampleState.tabId,
          text: appsampleState.loggedIn
            ? t('importer.status.appsample_ready', { count: appsampleState.foundIds.length })
            : t('importer.status.appsample_source_ready', { count: appsampleState.foundIds.length })
        };
      }
      if (!appsampleState.loggedIn) {
        return {
          ready: false,
          dot: 'is-warn',
          tabId: appsampleState.tabId,
          text: t('importer.status.appsample_need_login')
        };
      }
      return {
        ready: true,
        dot: 'is-ok',
        tabId: appsampleState.tabId,
        text: t('importer.status.appsample_ready', { count: appsampleState.foundIds.length })
      };
    }

    // kongying
    const kyRes = await sendBg({ kind: 'READ_KONGYING_TAB' });
    if (kyRes && kyRes.ok) {
      kongyingState = {
        tabId: kyRes.tabId || null,
        ids: Array.isArray(kyRes.ids) ? kyRes.ids : []
      };
      return {
        ready: true,
        dot: 'is-ok',
        tabId: kongyingState.tabId,
        text: t('importer.status.kongying_ready', { count: kongyingState.ids.length })
      };
    }
    kongyingState = { tabId: null, ids: [] };
    return {
      ready: false,
      dot: 'is-warn',
      tabId: null,
      text: role === 'source'
        ? t('importer.status.kongying_source_no_tab')
        : t('importer.status.kongying_no_tab')
    };
  }

  async function refreshReadiness() {
    updateDirectionLabels();
    dotEngine.className = 'dot is-warn';
    textEngine.textContent = t('importer.status.checking');
    if (dotSource) dotSource.className = 'dot is-warn';
    if (textSource) textSource.textContent = t('importer.status.checking');
    dotHoyolab.className = 'dot is-warn';
    textHoyolab.textContent = t('importer.status.checking');

    const wantSource = activeSource;
    const wantTarget = activeTarget;
    const [stRes, srcStatus, tgtStatus] = await Promise.all([
      apiRequest('/status', 'GET'),
      checkProviderStatus(wantSource, 'source'),
      checkProviderStatus(wantTarget, 'target')
    ]);

    engineOnline = Boolean(stRes && stRes.ok);
    if (engineOnline) {
      dotEngine.className = 'dot is-ok';
      textEngine.textContent = t('importer.status.engine_online');
    } else {
      dotEngine.className = 'dot is-err';
      textEngine.textContent = t('importer.status.engine_offline');
    }

    if (wantSource === activeSource) {
      if (dotSource) dotSource.className = `dot ${(srcStatus && srcStatus.dot) || 'is-warn'}`;
      if (textSource) textSource.textContent = (srcStatus && srcStatus.text) || '';
    }

    if (wantTarget === activeTarget) {
      targetReady = Boolean(tgtStatus && tgtStatus.ready);
      targetTabId = tgtStatus ? tgtStatus.tabId : null;
      dotHoyolab.className = `dot ${(tgtStatus && tgtStatus.dot) || 'is-err'}`;
      textHoyolab.textContent = (tgtStatus && tgtStatus.text) || '';
    }

    updateSelectionTotals();
  }

  async function ensureBrowserInstanceId() {
    if (browserInstanceId) return browserInstanceId;
    const res = await sendBg({ kind: 'GET_BROWSER_INSTANCE_ID' });
    if (res && res.ok && typeof res.browserInstanceId === 'string' && res.browserInstanceId.trim()) {
      browserInstanceId = res.browserInstanceId.trim();
    }
    return browserInstanceId;
  }

  function isSnapshotAccountMismatch(snap) {
    const tgt = (snap && snap.target) || 'hoyolab';
    if (snap && snap.target_account_id) {
      if (tgt === 'hoyolab' && hoyolabState.loggedIn && hoyolabState.accountId) {
        return snap.target_account_id !== hoyolabState.accountId;
      }
      if (tgt === 'appsample' && appsampleState.loggedIn && appsampleState.accountId) {
        return snap.target_account_id !== appsampleState.accountId;
      }
    }
    if (snap && snap.browser_instance_id && browserInstanceId) {
      if (tgt === 'kongying' || !snap.target_account_id) {
        return snap.browser_instance_id !== browserInstanceId;
      }
    }
    return false;
  }

  function showPreviewState(mode) {
    previewEmpty.hidden = mode !== 'empty';
    previewLoading.hidden = mode !== 'loading';
    previewBody.hidden = mode !== 'ready';
  }

  function computeSelectedMapIds() {
    const out = {};
    let total = 0;
    if (!currentPreview || !Array.isArray(currentPreview.maps)) {
      return { byMap: out, total: 0 };
    }
    const wantExact = chkTierExact.checked;
    const wantMed = chkTierMedium.checked;
    const wantAmbig = chkTierAmbig.checked;

    for (const m of currentPreview.maps) {
      if (!enabledMaps.has(m.map_id)) continue;
      const ids = new Set();
      if (wantExact) {
        for (const id of (m.exact_ids || [])) ids.add(Number(id));
        for (const id of (m.high_ids || [])) ids.add(Number(id));
      }
      if (wantMed) {
        for (const id of (m.medium_ids || [])) ids.add(Number(id));
      }
      if (wantAmbig) {
        for (const id of (m.ambiguous_ids || [])) ids.add(Number(id));
      }
      if (ids.size > 0) {
        const sorted = Array.from(ids).sort((a, b) => a - b);
        out[String(m.map_id)] = sorted;
        total += sorted.length;
      }
    }
    return { byMap: out, total };
  }

  function updateSelectionTotals() {
    const tgt = (currentPreview && currentPreview.target) || activeTarget;
    const isKyTarget = tgt === 'kongying';
    if (btnDownloadKongying) {
      btnDownloadKongying.hidden = !currentPreview || !isKyTarget;
    }
    if (!currentPreview) {
      btnStartSync.disabled = true;
      if (btnDownloadKongying) btnDownloadKongying.disabled = true;
      setBtnLabel(btnStartSync, t('importer.sync.start_btn'));
      return;
    }
    const { total } = computeSelectedMapIds();
    kpiSelected.textContent = String(total);
    btnStartSync.disabled = syncRunning || total === 0 || !targetReady;
    if (btnDownloadKongying) {
      btnDownloadKongying.disabled = syncRunning || total === 0;
    }
    setBtnLabel(
      btnStartSync,
      t('importer.sync.start_btn_count', { count: total, target: providerName(tgt) })
    );

    // Update per-map "ready" column
    for (const row of mapTableBody.querySelectorAll('tr[data-map-id]')) {
      const mid = Number(row.dataset.mapId);
      const m = currentPreview.maps.find((x) => x.map_id === mid);
      const readyCell = row.querySelector('.col-ready');
      if (!m || !readyCell) continue;
      let c = 0;
      if (chkTierExact.checked) c += (m.exact_ids || []).length + (m.high_ids || []).length;
      if (chkTierMedium.checked) c += (m.medium_ids || []).length;
      if (chkTierAmbig.checked) c += (m.ambiguous_ids || []).length;
      readyCell.textContent = String(c);
    }
  }

  function renderPreview(preview) {
    currentPreview = preview;
    enabledMaps = new Set((preview.maps || []).map((m) => m.map_id));

    const tot = preview.totals || {};
    kpiSource.textContent = String(tot.source_pins || 0);
    kpiAlready.textContent = String(tot.already_marked || 0);
    kpiUnmatched.textContent = String(tot.unmatched || 0);

    const exactHighCnt = (tot.exact || 0) + (tot.high || 0);
    cntTierExact.textContent = String(exactHighCnt);
    cntTierMedium.textContent = String(tot.medium || 0);
    cntTierAmbig.textContent = String(tot.ambiguous || 0);

    chkTierExact.checked = true;
    chkTierMedium.checked = true;
    chkTierAmbig.checked = false;

    // Render category chips safely via DOM APIs
    categoryChips.textContent = '';
    const catLabels = {
      oculi: t('importer.cat.oculi'),
      shrines: t('importer.cat.shrines'),
      chests: t('importer.cat.chests'),
      puzzles: t('importer.cat.puzzles'),
      waypoints: t('importer.cat.waypoints'),
      other: t('importer.cat.other')
    };
    const catCounts = tot.category_counts || {};
    for (const key of ['oculi', 'shrines', 'chests', 'puzzles', 'waypoints', 'other']) {
      const val = Number(catCounts[key] || 0);
      if (val <= 0) continue;
      const chip = document.createElement('span');
      chip.className = 'cat-chip';
      chip.textContent = `${catLabels[key]}: ${val}`;
      categoryChips.appendChild(chip);
    }

    // Render per-map rows
    mapTableBody.textContent = '';
    for (const m of (preview.maps || [])) {
      const tr = document.createElement('tr');
      tr.dataset.mapId = String(m.map_id);

      const tdChk = document.createElement('td');
      const chk = document.createElement('input');
      chk.type = 'checkbox';
      chk.checked = true;
      chk.addEventListener('change', () => {
        if (chk.checked) enabledMaps.add(m.map_id);
        else enabledMaps.delete(m.map_id);
        updateSelectionTotals();
      });
      tdChk.appendChild(chk);

      const tdName = document.createElement('td');
      tdName.textContent = `${m.map_name} (#${m.map_id})`;
      const tdSrc = document.createElement('td');
      tdSrc.textContent = String(m.source_count || 0);
      const tdReady = document.createElement('td');
      tdReady.className = 'col-ready';
      const tdAlready = document.createElement('td');
      tdAlready.textContent = String(m.already_marked_count || 0);
      const tdUnm = document.createElement('td');
      tdUnm.textContent = String(m.unmatched_count || 0);
      const tdRmse = document.createElement('td');
      tdRmse.textContent = m.rmse_px ? `${m.rmse_px} px` : '-';

      tr.append(tdChk, tdName, tdSrc, tdReady, tdAlready, tdUnm, tdRmse);
      mapTableBody.appendChild(tr);
    }

    setBanner(syncBanner, '');
    progressWrap.hidden = true;
    btnReloadMap.hidden = true;
    showPreviewState('ready');
    updateSelectionTotals();
  }

  async function ensureBrowserInstanceId() {
    if (browserInstanceId) return browserInstanceId;
    const res = await sendBg({ kind: 'GET_BROWSER_INSTANCE_ID' });
    if (res && res.ok && typeof res.browserInstanceId === 'string' && res.browserInstanceId.trim()) {
      browserInstanceId = res.browserInstanceId.trim();
    }
    return browserInstanceId;
  }

  function isSnapshotAccountMismatch(snap) {
    const tgt = (snap && snap.target) || 'hoyolab';
    if (snap && snap.target_account_id) {
      if (tgt === 'hoyolab' && hoyolabState.loggedIn && hoyolabState.accountId) {
        return snap.target_account_id !== hoyolabState.accountId;
      }
      if (tgt === 'appsample' && appsampleState.loggedIn && appsampleState.accountId) {
        return snap.target_account_id !== appsampleState.accountId;
      }
    }
    if (snap && snap.browser_instance_id && browserInstanceId) {
      if (tgt === 'kongying' || !snap.target_account_id) {
        return snap.browser_instance_id !== browserInstanceId;
      }
    }
    return false;
  }

  async function runPreviewRequest(payload, loadingMsg) {
    if (!engineOnline) {
      setBanner(sourceBanner, t('importer.err.engine_offline'), 'error');
      return false;
    }
    setBanner(sourceBanner, '');
    previewLoadingText.textContent = loadingMsg || t('importer.preview.loading');
    showPreviewState('loading');

    const tgt = activeTarget;
    const targetPayload = { target: tgt };

    if (tgt === 'hoyolab') {
      const mkRes = await sendBg({ kind: 'HOYOLAB_GET_MARKED', mapIds: PERMANENT_MAP_IDS });
      if (mkRes && mkRes.ok && mkRes.loggedIn) {
        hoyolabState = {
          loggedIn: true,
          tabId: mkRes.tabId || hoyolabState.tabId,
          markedByMap: mkRes.markedByMap || {}
        };
      }
      targetPayload.already_marked_by_map = hoyolabState.markedByMap || {};
    } else if (tgt === 'appsample') {
      const asRes = await sendBg({ kind: 'READ_APPSAMPLE_TAB', includeCatalog: true });
      if (!asRes || !asRes.ok || !asRes.catalogReady || !asRes.markers) {
        showPreviewState('empty');
        setBanner(sourceBanner, t('importer.err.appsample_need_tab_catalog'), 'warn');
        return false;
      }
      appsampleState = {
        tabId: asRes.tabId || null,
        loggedIn: Boolean(asRes.loggedIn),
        catalogReady: Boolean(asRes.catalogReady),
        foundIds: Array.isArray(asRes.foundIds) ? asRes.foundIds : []
      };
      targetPayload.appsample_target_catalog = asRes.markers;
      targetPayload.target_marked_ids = appsampleState.foundIds;
    } else if (tgt === 'kongying') {
      const kyRes = await sendBg({ kind: 'READ_KONGYING_TAB' });
      if (kyRes && kyRes.ok) {
        kongyingState = {
          tabId: kyRes.tabId || null,
          ids: Array.isArray(kyRes.ids) ? kyRes.ids : []
        };
        targetPayload.target_marked_ids = kongyingState.ids;
      }
    }

    const res = await apiRequest('/cross_map_import_preview', 'POST', {
      ...payload,
      ...targetPayload
    });

    if (!res || !res.ok || !res.data || res.data.ok === false) {
      showPreviewState('empty');
      const errText = (res && res.data && res.data.error) || (res && res.error) || 'Preview failed';
      setBanner(sourceBanner, t('importer.err.preview_failed', { error: errText }), 'error');
      return false;
    }

    const maps = res.data.maps || [];
    if (maps.length === 0) {
      showPreviewState('empty');
      setBanner(sourceBanner, t('importer.err.no_pins_found'), 'warn');
      return false;
    }

    await refreshReadiness();
    renderPreview(res.data);
    return true;
  }

  // -------------------------------------------------------------------------
  // Source Actions
  // -------------------------------------------------------------------------

  async function handleReadHoyolabTab() {
    setBanner(sourceBanner, '');
    const granted = await requestOptionalOrigins([
      ...originsForProvider('hoyolab'),
      ...originsForProvider(activeTarget)
    ]);
    if (!granted) {
      setBanner(sourceBanner, t('importer.err.permission_denied'), 'warn');
      return;
    }
    btnReadHoyolab.disabled = true;
    const mkRes = await sendBg({ kind: 'HOYOLAB_GET_MARKED', mapIds: PERMANENT_MAP_IDS });
    btnReadHoyolab.disabled = false;

    if (!mkRes || !mkRes.ok || !mkRes.loggedIn) {
      const msg = (mkRes && mkRes.noTab)
        ? t('importer.status.hoyolab_no_tab')
        : t('importer.status.hoyolab_need_login');
      setBanner(sourceBanner, msg, 'warn');
      return;
    }

    const markedByMap = mkRes.markedByMap || {};
    const total = Object.values(markedByMap).reduce(
      (sum, arr) => sum + (Array.isArray(arr) ? arr.length : 0),
      0
    );
    if (total === 0) {
      setBanner(sourceBanner, t('importer.hoyolab.zero_marked'), 'warn');
      return;
    }

    setBanner(
      sourceBanner,
      t('importer.hoyolab.tab_read_ok', { count: total, target: providerName(activeTarget) }),
      'success'
    );
    await runPreviewRequest(
      {
        source: 'hoyolab',
        source_marked_by_map: markedByMap
      },
      t('importer.preview.matching_hoyolab', { count: total, target: providerName(activeTarget) })
    );
  }

  async function handleReadAppsampleTab() {
    setBanner(sourceBanner, '');
    const granted = await requestOptionalOrigins([
      ...originsForProvider('appsample'),
      ...originsForProvider(activeTarget)
    ]);
    if (!granted) {
      setBanner(sourceBanner, t('importer.err.permission_denied'), 'warn');
      return;
    }
    btnReadAppsample.disabled = true;
    const res = await sendBg({ kind: 'READ_APPSAMPLE_TAB' });
    btnReadAppsample.disabled = false;

    if (!res || !res.ok) {
      const msg = (res && res.noTab)
        ? t('importer.appsample.no_tab')
        : t('importer.err.read_failed', { error: (res && res.error) || 'Unknown error' });
      setBanner(sourceBanner, msg, 'warn');
      return;
    }
    if (!res.foundIds || res.foundIds.length === 0) {
      setBanner(sourceBanner, t('importer.appsample.zero_marked'), 'warn');
      return;
    }
    if (!res.markers || res.markers.length === 0) {
      setBanner(sourceBanner, t('importer.appsample.no_catalog'), 'warn');
      return;
    }

    setBanner(
      sourceBanner,
      t('importer.appsample.tab_read_ok', { count: res.foundIds.length }),
      'success'
    );
    await runPreviewRequest(
      {
        source: 'appsample',
        found_ids: res.foundIds,
        markers: res.markers
      },
      t('importer.preview.matching_appsample', { count: res.foundIds.length })
    );
  }

  // Travel Guide exports `{ version, exportedAt, collected: { "<markerId>": <timestampMs> } }`
  // using the same marker IDs as Appsample v5, with no coordinates embedded.
  function parseTravelGuideCollected(parsed) {
    if (
      !parsed ||
      typeof parsed !== 'object' ||
      Array.isArray(parsed) ||
      parsed.markers ||
      parsed.catalog ||
      !parsed.collected ||
      typeof parsed.collected !== 'object' ||
      Array.isArray(parsed.collected)
    ) {
      return null;
    }
    const ids = new Set();
    for (const [key, val] of Object.entries(parsed.collected)) {
      if (!/^\d+$/.test(key)) continue;
      if (typeof val !== 'number' || !Number.isFinite(val)) continue;
      const n = Number(key);
      if (Number.isSafeInteger(n) && n > 0) ids.add(n);
    }
    return Array.from(ids).sort((a, b) => a - b);
  }

  async function previewTravelGuideIds(tgIds) {
    if (tgIds.length === 0) {
      setBanner(sourceBanner, t('importer.appsample.travel_guide_empty'), 'warn');
      return;
    }
    const res = await sendBg({ kind: 'READ_APPSAMPLE_TAB', filterIds: tgIds });
    if (!res || !res.ok) {
      const msg = (res && res.noTab)
        ? t('importer.appsample.travel_guide_need_tab', { count: tgIds.length })
        : t('importer.err.read_failed', { error: (res && res.error) || 'Unknown error' });
      setBanner(sourceBanner, msg, 'warn');
      return;
    }
    if (!res.catalogReady || !Array.isArray(res.markers) || res.markers.length === 0) {
      setBanner(sourceBanner, t('importer.status.appsample_loading'), 'warn');
      return;
    }
    const availableIds = new Set(res.markers.map((m) => Number(m.id)));
    const resolvedCount = tgIds.reduce((sum, id) => sum + (availableIds.has(id) ? 1 : 0), 0);
    const missingCount = tgIds.length - resolvedCount;
    if (resolvedCount === 0) {
      setBanner(sourceBanner, t('importer.appsample.travel_guide_none_resolved', { count: tgIds.length }), 'warn');
      return;
    }
    const ok = await runPreviewRequest(
      {
        source: 'appsample',
        found_ids: tgIds,
        markers: res.markers
      },
      t('importer.preview.matching_appsample', { count: resolvedCount })
    );
    if (ok) {
      const msg = missingCount > 0
        ? t('importer.appsample.travel_guide_loaded_partial', {
            resolved: resolvedCount,
            total: tgIds.length,
            missing: missingCount
          })
        : t('importer.appsample.travel_guide_loaded', { count: resolvedCount });
      setBanner(sourceBanner, msg, 'success');
    }
  }

  async function handleTravelGuideFiles(fileList) {
    const files = Array.from(fileList || []);
    if (files.length === 0) return;
    const permPromise = requestOptionalOrigins([
      ...originsForProvider('appsample'),
      ...originsForProvider(activeTarget)
    ]);
    try {
      if (!(await permPromise)) {
        setBanner(sourceBanner, t('importer.err.permission_denied'), 'warn');
        return;
      }
      const lowerName = (f) => String((f && f.name) || '').toLowerCase();
      const ldbLogFiles = files.filter((f) => lowerName(f).endsWith('.ldb') || lowerName(f).endsWith('.log'));
      const jsonFile = files.find((f) => lowerName(f).endsWith('.json'));

      if (ldbLogFiles.length > 0) {
        if (!window.GHTravelGuideReader || typeof window.GHTravelGuideReader.extractFromLevelDbBuffers !== 'function') {
          setBanner(sourceBanner, t('importer.err.read_failed', { error: 'Travel Guide reader unavailable' }), 'error');
          return;
        }
        setBanner(sourceBanner, t('importer.travel_guide.reading_files', { count: ldbLogFiles.length }), 'info');
        const buffers = [];
        for (const f of ldbLogFiles) {
          const ab = await f.arrayBuffer();
          buffers.push({ name: f.name, bytes: new Uint8Array(ab) });
        }
        const extracted = window.GHTravelGuideReader.extractFromLevelDbBuffers(buffers);
        if (!extracted || !extracted.ok) {
          const code = (extracted && extracted.errorCode) || '';
          const msg = code === 'empty_collected'
            ? t('importer.appsample.travel_guide_empty')
            : code === 'invalid_data'
              ? t('importer.appsample.invalid_file')
              : t('importer.travel_guide.no_data_in_files');
          setBanner(sourceBanner, msg, 'warn');
          return;
        }
        await previewTravelGuideIds(extracted.ids);
        return;
      }

      if (jsonFile) {
        await handleAppsampleFile(jsonFile);
        return;
      }

      setBanner(sourceBanner, t('importer.travel_guide.wrong_files'), 'warn');
    } catch (err) {
      setBanner(sourceBanner, t('importer.err.invalid_json', { error: err.message }), 'error');
    }
  }

  async function handleCopyTravelGuidePath() {
    const pathText = (tgLevelDbPathEl && tgLevelDbPathEl.textContent)
      || '%LOCALAPPDATA%\\Overwolf\\CefBrowserCache\\Default\\Local Storage\\leveldb';
    try {
      await navigator.clipboard.writeText(pathText);
      const labelEl = btnCopyTgPath && btnCopyTgPath.querySelector('.btn-label');
      if (labelEl) {
        labelEl.textContent = t('importer.travel_guide.copied');
        setTimeout(() => {
          labelEl.textContent = t('importer.travel_guide.copy_path');
        }, 1600);
      }
    } catch (_err) {
      // Ignore clipboard failures; user can still select text manually.
    }
  }

  async function handleAppsampleFile(file) {
    if (!file) return;
    const permPromise = requestOptionalOrigins([
      ...originsForProvider('appsample'),
      ...originsForProvider(activeTarget)
    ]);
    try {
      const text = await file.text();
      if (!(await permPromise)) {
        setBanner(sourceBanner, t('importer.err.permission_denied'), 'warn');
        return;
      }
      const parsed = JSON.parse(text);
      const tgIds = parseTravelGuideCollected(parsed);
      if (tgIds !== null) {
        await previewTravelGuideIds(tgIds);
        return;
      }
      if (!parsed || typeof parsed !== 'object') {
        setBanner(sourceBanner, t('importer.appsample.invalid_file'), 'error');
        return;
      }
      const foundIds = parsed.found_ids || parsed.ids || null;
      const markers = parsed.markers || parsed.catalog || (Array.isArray(parsed) ? parsed : null);
      if (!markers) {
        setBanner(sourceBanner, t('importer.appsample.invalid_file'), 'error');
        return;
      }
      await runPreviewRequest(
        {
          source: 'appsample',
          ...(foundIds ? { found_ids: foundIds } : {}),
          markers
        },
        t('importer.preview.loading')
      );
    } catch (err) {
      setBanner(sourceBanner, t('importer.err.invalid_json', { error: err.message }), 'error');
    }
  }

  async function handleKongyingFile(file) {
    if (!file) return;
    const permPromise = requestOptionalOrigins(originsForProvider(activeTarget));
    try {
      const text = await file.text();
      if (!(await permPromise)) {
        setBanner(sourceBanner, t('importer.err.permission_denied'), 'warn');
        return;
      }
      const parsed = JSON.parse(text);
      await runPreviewRequest(
        {
          source: 'kongying',
          kongying_payload: parsed
        },
        t('importer.preview.matching_kongying')
      );
    } catch (err) {
      setBanner(sourceBanner, t('importer.err.invalid_json', { error: err.message }), 'error');
    }
  }

  async function handleReadKongyingTab() {
    setBanner(sourceBanner, '');
    const granted = await requestOptionalOrigins([
      ...originsForProvider('kongying'),
      ...originsForProvider(activeTarget)
    ]);
    if (!granted) {
      setBanner(sourceBanner, t('importer.err.permission_denied'), 'warn');
      return;
    }
    btnReadKongying.disabled = true;
    const res = await sendBg({ kind: 'READ_KONGYING_TAB' });
    btnReadKongying.disabled = false;

    if (!res || !res.ok) {
      const msg = (res && res.noTab)
        ? t('importer.kongying.no_tab')
        : t('importer.err.read_failed', { error: (res && res.error) || 'Unknown error' });
      setBanner(sourceBanner, msg, 'warn');
      return;
    }
    if (!res.ids || res.ids.length === 0) {
      setBanner(sourceBanner, t('importer.kongying.zero_marked'), 'warn');
      return;
    }

    setBanner(sourceBanner, t('importer.kongying.tab_read_ok', { count: res.ids.length }), 'success');
    await runPreviewRequest(
      {
        source: 'kongying',
        kongying_ids: res.ids
      },
      t('importer.preview.matching_kongying')
    );
  }

  // -------------------------------------------------------------------------
  // Undo Snapshot Persistence (chrome.storage.local + Rust backend mirror)
  // -------------------------------------------------------------------------

  function readLocalSnapshots() {
    return new Promise((resolve) => {
      try {
        chrome.storage.local.get([UNDO_STORAGE_KEY], (data) => {
          void chrome.runtime.lastError;
          resolve(Array.isArray(data && data[UNDO_STORAGE_KEY]) ? data[UNDO_STORAGE_KEY] : []);
        });
      } catch (e) {
        resolve([]);
      }
    });
  }

  function writeLocalSnapshots(list) {
    return new Promise((resolve) => {
      try {
        chrome.storage.local.set({ [UNDO_STORAGE_KEY]: list.slice(0, 10) }, () => {
          void chrome.runtime.lastError;
          resolve();
        });
      } catch (e) {
        resolve();
      }
    });
  }

  async function saveUndoSnapshot(snapshot) {
    const local = await readLocalSnapshots();
    const merged = [snapshot, ...local.filter((s) => s.id !== snapshot.id)].slice(0, 10);
    await writeLocalSnapshots(merged);
    if (engineOnline) {
      await apiRequest('/cross_map_import_history', 'POST', { action: 'save', snapshot });
    }
    await loadAndRenderHistory();
  }

  async function markSnapshotReverted(id) {
    const local = await readLocalSnapshots();
    const updated = local.map((s) =>
      s.id === id ? { ...s, reverted: true, reverted_at: Math.floor(Date.now() / 1000) } : s
    );
    await writeLocalSnapshots(updated);
    if (engineOnline) {
      await apiRequest('/cross_map_import_history', 'POST', { action: 'mark_reverted', id });
    }
    await loadAndRenderHistory();
  }

  async function loadAndRenderHistory() {
    await ensureBrowserInstanceId();
    const local = await readLocalSnapshots();
    let backend = [];
    if (engineOnline) {
      const res = await apiRequest('/cross_map_import_history', 'POST', { action: 'list' });
      if (res && res.ok && res.data && Array.isArray(res.data.snapshots)) {
        backend = res.data.snapshots;
      }
    }
    const byId = new Map();
    for (const s of [...backend, ...local]) {
      if (!s || !s.id) continue;
      const prev = byId.get(s.id);
      if (!prev || (s.reverted && !prev.reverted)) {
        byId.set(s.id, s);
      }
    }
    const sorted = Array.from(byId.values()).sort((a, b) => (b.created_at || 0) - (a.created_at || 0));

    historyList.textContent = '';
    if (sorted.length === 0) {
      const empty = document.createElement('div');
      empty.className = 'history-empty';
      empty.textContent = t('importer.history.empty');
      historyList.appendChild(empty);
      return;
    }

    for (const snap of sorted) {
      const row = document.createElement('div');
      row.className = 'history-row';

      const meta = document.createElement('div');
      meta.className = 'history-meta';
      const title = document.createElement('div');
      title.className = 'history-title';
      const srcLabel = providerName(snap.source || 'appsample');
      const tgtLabel = providerName(snap.target || 'hoyolab');
      const mapCnt = Object.keys(snap.maps || {}).length;
      title.textContent = t('importer.history.item_title', {
        source: srcLabel,
        target: tgtLabel,
        count: snap.total_applied || 0,
        maps: mapCnt
      });
      const sub = document.createElement('div');
      sub.className = 'history-sub';
      const dt = snap.created_at ? new Date(snap.created_at * 1000).toLocaleString() : '';
      sub.textContent = `${dt} · ID: ${snap.id}`;
      meta.append(title, sub);
      row.appendChild(meta);

      if (snap.reverted) {
        const badge = document.createElement('span');
        badge.className = 'badge-reverted';
        badge.textContent = t('importer.history.reverted_badge');
        row.appendChild(badge);
      } else {
        const undoBtn = document.createElement('button');
        undoBtn.type = 'button';
        undoBtn.className = 'btn btn-danger btn-sm';
        undoBtn.textContent = t('importer.history.undo_btn', { count: snap.total_applied || 0 });
        if (isSnapshotAccountMismatch(snap)) {
          undoBtn.disabled = true;
          undoBtn.title = t('importer.history.undo_error', { error: 'account_mismatch' });
        }
        undoBtn.addEventListener('click', () => handleUndoSnapshot(snap, undoBtn));
        row.appendChild(undoBtn);
      }
      historyList.appendChild(row);
    }
  }

  // -------------------------------------------------------------------------
  // Live Batch Mark & 1-Click Rollback Engine
  // -------------------------------------------------------------------------

  async function executeHoyolabBatchLoop(tabId, byMap, isDelete, onProgress, expectedAccountId = null) {
    const entries = Object.entries(byMap);
    const totalPins = entries.reduce((sum, [, arr]) => sum + arr.length, 0);
    let donePins = 0;
    const appliedByMap = {};

    for (const [midStr, allIds] of entries) {
      const mapId = Number(midStr);
      appliedByMap[midStr] = [];
      for (let i = 0; i < allIds.length; i += BATCH_SIZE) {
        if (cancelRequested) {
          return { cancelled: true, donePins, totalPins, appliedByMap };
        }
        const slice = allIds.slice(i, i + BATCH_SIZE);
        let batchOk = false;
        let lastErr = '';
        for (let attempt = 0; attempt < 3; attempt++) {
          const res = await sendBg({
            kind: 'HOYOLAB_BATCH_MARK',
            tabId,
            mapId,
            pointIds: slice,
            isDelete,
            expectedAccountId
          });
          if (res && res.ok) {
            batchOk = true;
            break;
          }
          lastErr = (res && (res.message || res.error)) || 'Batch request failed';
          if (res && res.noTab) break;
          await sleep(900 * (attempt + 1));
        }
        if (!batchOk) {
          return { cancelled: false, error: lastErr, donePins, totalPins, appliedByMap };
        }
        appliedByMap[midStr].push(...slice);
        donePins += slice.length;
        onProgress(donePins, totalPins, mapId);
        if (i + BATCH_SIZE < allIds.length) {
          await sleep(BATCH_DELAY_MS);
        }
      }
    }
    return { cancelled: false, error: null, donePins, totalPins, appliedByMap };
  }

  async function executeTargetWrite(target, tabId, byMap, isDelete, onProgress, expectedAccountId = null) {
    if (target === 'hoyolab') {
      return executeHoyolabBatchLoop(tabId, byMap, isDelete, onProgress, expectedAccountId);
    }

    const entries = Object.entries(byMap);
    const flatIds = [];
    const seen = new Set();
    for (const [, arr] of entries) {
      for (const raw of (arr || [])) {
        const n = Number(raw);
        if (Number.isInteger(n) && n > 0 && !seen.has(n)) {
          seen.add(n);
          flatIds.push(n);
        }
      }
    }
    if (flatIds.length === 0) {
      return { cancelled: false, error: null, donePins: 0, totalPins: 0, appliedByMap: {} };
    }

    const kind = target === 'appsample' ? 'APPSAMPLE_BATCH_MARK' : 'KONGYING_BATCH_MARK';
    const res = await sendBg({
      kind,
      tabId,
      markerIds: flatIds,
      isDelete,
      expectedAccountId
    });
    if (!res || !res.ok) {
      return {
        cancelled: false,
        error: (res && (res.message || res.error)) || 'Target write failed',
        donePins: 0,
        totalPins: flatIds.length,
        appliedByMap: {}
      };
    }

    onProgress(flatIds.length, flatIds.length, 0);
    return {
      cancelled: false,
      error: null,
      donePins: flatIds.length,
      totalPins: flatIds.length,
      appliedByMap: byMap
    };
  }

  async function handleStartSync() {
    if (syncRunning || !currentPreview || !targetReady) return;
    const tgt = currentPreview.target || activeTarget;
    const { byMap, total } = computeSelectedMapIds();
    if (total === 0) return;

    syncRunning = true;
    cancelRequested = false;
    btnStartSync.disabled = true;
    if (btnDownloadKongying) btnDownloadKongying.disabled = true;
    btnCancelSync.hidden = tgt !== 'hoyolab';
    btnReloadMap.hidden = true;
    progressWrap.hidden = false;
    progressBar.style.width = '0%';
    progressLabel.textContent = tgt === 'hoyolab'
      ? `0 / ${total}`
      : t('importer.sync.progress_target', { count: total, target: providerName(tgt) });
    progressPct.textContent = '0%';
    setBanner(syncBanner, '');

    const startExpectedAccountId =
      tgt === 'hoyolab'
        ? (hoyolabState.accountId || null)
        : (tgt === 'appsample' ? (appsampleState.accountId || null) : null);
    const res = await executeTargetWrite(tgt, targetTabId, byMap, false, (done, tot, mapId) => {
      const pct = tot > 0 ? Math.round((done / tot) * 100) : 100;
      progressBar.style.width = `${pct}%`;
      progressLabel.textContent = tgt === 'hoyolab'
        ? t('importer.sync.progress', { done, total: tot, mapId })
        : t('importer.sync.progress_target', { count: tot, target: providerName(tgt) });
      progressPct.textContent = `${pct}%`;
    }, startExpectedAccountId);

    syncRunning = false;
    btnCancelSync.hidden = true;

    // ALWAYS save an Undo snapshot for every pin that actually reached the target
    const nonEmptyMaps = {};
    let totalApplied = 0;
    for (const [midStr, arr] of Object.entries(res.appliedByMap || {})) {
      if (arr.length > 0) {
        nonEmptyMaps[midStr] = arr;
        totalApplied += arr.length;
      }
    }
    if (totalApplied > 0) {
      const instId = await ensureBrowserInstanceId();
      const acctId = startExpectedAccountId;
      await saveUndoSnapshot({
        id: `imp_${Date.now()}`,
        created_at: Math.floor(Date.now() / 1000),
        source: currentPreview.source || activeSource,
        target: tgt,
        target_account_id: acctId,
        browser_instance_id: instId,
        total_applied: totalApplied,
        maps: nonEmptyMaps,
        reverted: false
      });
      if (tgt === 'hoyolab') {
        await sendBg({ kind: 'HOYOLAB_REFRESH_AFTER_IMPORT', reload: false });
        setBtnLabel(btnReloadMap, t('importer.sync.reload_target_btn', { target: providerName(tgt) }));
        btnReloadMap.hidden = false;
      }
    }

    if (res.error) {
      setBanner(
        syncBanner,
        t('importer.sync.partial_error', { done: totalApplied, total, error: res.error }),
        'error'
      );
    } else if (res.cancelled) {
      setBanner(
        syncBanner,
        t('importer.sync.cancelled', { done: totalApplied, total }),
        'warn'
      );
    } else {
      setBanner(
        syncBanner,
        t('importer.sync.done_target', { count: totalApplied, target: providerName(tgt) }),
        'success'
      );
    }

    await refreshReadiness();
  }

  async function handleUndoSnapshot(snap, btnEl) {
    if (syncRunning) return;
    const tgt = snap.target || 'hoyolab';
    const granted = await requestOptionalOrigins(originsForProvider(tgt));
    if (!granted) {
      setBanner(syncBanner, t('importer.err.permission_denied'), 'warn');
      return;
    }
    const tgtCheck = await checkProviderStatus(tgt);
    if (!tgtCheck || !tgtCheck.ready) {
      setBanner(
        syncBanner,
        t('importer.err.target_not_ready', {
          target: providerName(tgt),
          reason: (tgtCheck && tgtCheck.text) || ''
        }),
        'warn'
      );
      return;
    }
    await ensureBrowserInstanceId();
    if (isSnapshotAccountMismatch(snap)) {
      setBanner(
        syncBanner,
        t('importer.history.undo_error', { error: 'account_mismatch' }),
        'error'
      );
      await loadAndRenderHistory();
      return;
    }

    syncRunning = true;
    cancelRequested = false;
    btnEl.disabled = true;
    progressWrap.hidden = false;
    setBanner(syncBanner, '');

    const res = await executeTargetWrite(
      tgt,
      tgtCheck.tabId,
      snap.maps || {},
      true,
      (done, tot, mapId) => {
        const pct = tot > 0 ? Math.round((done / tot) * 100) : 100;
        progressBar.style.width = `${pct}%`;
        progressLabel.textContent = tgt === 'hoyolab'
          ? t('importer.history.undo_progress', { done, total: tot, mapId })
          : t('importer.sync.progress_target', { count: tot, target: providerName(tgt) });
        progressPct.textContent = `${pct}%`;
      },
      snap.target_account_id || null
    );

    syncRunning = false;
    if (res.error) {
      btnEl.disabled = false;
      setBanner(syncBanner, t('importer.history.undo_error', { error: res.error }), 'error');
    } else {
      await markSnapshotReverted(snap.id);
      if (tgt === 'hoyolab') {
        await sendBg({ kind: 'HOYOLAB_REFRESH_AFTER_IMPORT', reload: false });
        setBtnLabel(btnReloadMap, t('importer.sync.reload_target_btn', { target: providerName(tgt) }));
        btnReloadMap.hidden = false;
      }
      setBanner(
        syncBanner,
        t('importer.history.undo_done_target', { count: res.donePins, target: providerName(tgt) }),
        'success'
      );
    }
    await refreshReadiness();
  }

  function handleDownloadKongyingJson() {
    if (!currentPreview) return;
    const { byMap, total } = computeSelectedMapIds();
    if (total === 0) return;
    const merged = new Set(Array.isArray(kongyingState.ids) ? kongyingState.ids : []);
    for (const arr of Object.values(byMap)) {
      for (const id of arr) {
        const n = Number(id);
        if (Number.isInteger(n) && n > 0) merged.add(n);
      }
    }
    const sorted = Array.from(merged).sort((a, b) => a - b);
    const stamp = new Date().toISOString().replace(/[-:T]/g, '').slice(0, 15);
    const filename = `Data_KYJG_${stamp}.json`;
    const blob = new Blob([JSON.stringify({ Data_KYJG: sorted }, null, 2)], {
      type: 'application/json'
    });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = filename;
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
    setBanner(
      syncBanner,
      t('importer.sync.download_ky_done', { filename, count: sorted.length }),
      'success'
    );
  }

  // -------------------------------------------------------------------------
  // Drag & Drop + UI Listeners
  // -------------------------------------------------------------------------

  function bindDropzone(labelEl, inputEl, onFile) {
    if (!labelEl || !inputEl) return;
    inputEl.addEventListener('change', () => {
      const f = inputEl.files && inputEl.files[0];
      inputEl.value = '';
      if (f) onFile(f);
    });
    labelEl.addEventListener('dragover', (e) => {
      e.preventDefault();
      labelEl.classList.add('is-dragover');
    });
    labelEl.addEventListener('dragleave', () => labelEl.classList.remove('is-dragover'));
    labelEl.addEventListener('drop', (e) => {
      e.preventDefault();
      labelEl.classList.remove('is-dragover');
      const f = e.dataTransfer && e.dataTransfer.files && e.dataTransfer.files[0];
      if (f) onFile(f);
    });
  }

  function bindMultiDropzone(labelEl, inputEl, onFiles) {
    if (!labelEl || !inputEl) return;
    inputEl.addEventListener('change', () => {
      const files = inputEl.files ? Array.from(inputEl.files) : [];
      inputEl.value = '';
      if (files.length > 0) onFiles(files);
    });
    labelEl.addEventListener('dragover', (e) => {
      e.preventDefault();
      labelEl.classList.add('is-dragover');
    });
    labelEl.addEventListener('dragleave', () => labelEl.classList.remove('is-dragover'));
    labelEl.addEventListener('drop', (e) => {
      e.preventDefault();
      labelEl.classList.remove('is-dragover');
      const files = e.dataTransfer && e.dataTransfer.files ? Array.from(e.dataTransfer.files) : [];
      if (files.length > 0) onFiles(files);
    });
  }

  function applyDirectionUi() {
    const srcBtns = [
      [srcTabHoyolab, 'hoyolab'],
      [srcTabAppsample, 'appsample'],
      [srcTabKongying, 'kongying']
    ];
    for (const [btn, id] of srcBtns) {
      if (!btn) continue;
      const act = id === activeSource;
      btn.classList.toggle('is-active', act);
      btn.setAttribute('aria-pressed', String(act));
    }
    const tgtBtns = [
      [tgtTabHoyolab, 'hoyolab'],
      [tgtTabAppsample, 'appsample'],
      [tgtTabKongying, 'kongying']
    ];
    for (const [btn, id] of tgtBtns) {
      if (!btn) continue;
      const act = id === activeTarget;
      btn.classList.toggle('is-active', act);
      btn.setAttribute('aria-pressed', String(act));
    }
    if (panelHoyolab) panelHoyolab.hidden = activeSource !== 'hoyolab';
    if (panelAppsample) panelAppsample.hidden = activeSource !== 'appsample';
    if (panelKongying) panelKongying.hidden = activeSource !== 'kongying';
    updateDirectionLabels();
  }

  function switchDirection(nextSource, nextTarget) {
    if (syncRunning) return;
    const prevSource = activeSource;
    const prevTarget = activeTarget;
    let src = nextSource || prevSource;
    let tgt = nextTarget || prevTarget;
    if (src === tgt) {
      if (nextSource && nextSource !== prevSource) {
        tgt = prevSource;
      } else {
        src = prevTarget;
      }
    }
    activeSource = src;
    activeTarget = tgt;
    if (currentPreview && (currentPreview.source !== src || currentPreview.target !== tgt)) {
      currentPreview = null;
      showPreviewState('empty');
    }
    applyDirectionUi();
    setBanner(sourceBanner, '');
    refreshReadiness();
  }

  if (srcTabHoyolab) srcTabHoyolab.addEventListener('click', () => switchDirection('hoyolab', null));
  if (srcTabAppsample) srcTabAppsample.addEventListener('click', () => switchDirection('appsample', null));
  if (srcTabKongying) srcTabKongying.addEventListener('click', () => switchDirection('kongying', null));
  if (tgtTabHoyolab) tgtTabHoyolab.addEventListener('click', () => switchDirection(null, 'hoyolab'));
  if (tgtTabAppsample) tgtTabAppsample.addEventListener('click', () => switchDirection(null, 'appsample'));
  if (tgtTabKongying) tgtTabKongying.addEventListener('click', () => switchDirection(null, 'kongying'));
  if (btnSwapDirection) {
    btnSwapDirection.addEventListener('click', () => switchDirection(activeTarget, activeSource));
  }

  if (btnReadHoyolab) btnReadHoyolab.addEventListener('click', handleReadHoyolabTab);
  btnReadAppsample.addEventListener('click', handleReadAppsampleTab);
  if (btnCopyTgPath) btnCopyTgPath.addEventListener('click', handleCopyTravelGuidePath);
  btnReadKongying.addEventListener('click', handleReadKongyingTab);
  bindDropzone(inputAppsampleFile.closest('label'), inputAppsampleFile, handleAppsampleFile);
  if (inputTravelGuideFiles) {
    bindMultiDropzone(inputTravelGuideFiles.closest('label'), inputTravelGuideFiles, handleTravelGuideFiles);
  }
  bindDropzone(inputKongyingFile.closest('label'), inputKongyingFile, handleKongyingFile);

  chkTierExact.addEventListener('change', updateSelectionTotals);
  chkTierMedium.addEventListener('change', updateSelectionTotals);
  chkTierAmbig.addEventListener('change', updateSelectionTotals);

  btnStartSync.addEventListener('click', handleStartSync);
  if (btnDownloadKongying) {
    btnDownloadKongying.addEventListener('click', handleDownloadKongyingJson);
  }
  btnCancelSync.addEventListener('click', () => {
    cancelRequested = true;
  });
  btnReloadMap.addEventListener('click', async () => {
    await sendBg({ kind: 'HOYOLAB_REFRESH_AFTER_IMPORT', reload: true });
  });
  if (btnOpenSource) {
    btnOpenSource.addEventListener('click', () =>
      sendBg({ kind: 'OPEN_MAP_TAB', providerId: activeSource })
    );
  }
  btnOpenHoyolab.addEventListener('click', () =>
    sendBg({ kind: 'OPEN_MAP_TAB', providerId: activeTarget })
  );
  btnRecheck.addEventListener('click', async () => {
    await refreshReadiness();
    await loadAndRenderHistory();
  });

  if (btnLangToggle) {
    btnLangToggle.addEventListener('click', async (evt) => {
      if (!window.GHI18n) return;
      const clickedOpt = evt && evt.target && evt.target.closest ? evt.target.closest('.lang-opt') : null;
      const order = ['vi', 'en', 'ja', 'ru'];
      const cur = window.GHI18n.getLang();
      const candidate = clickedOpt ? clickedOpt.getAttribute('data-lang-opt') : null;
      const next = order.includes(candidate) ? candidate : order[(order.indexOf(cur) + 1) % order.length];
      await window.GHI18n.setLang(next);
      window.GHI18n.applyDom(document);
      updateLangToggleUi();
      applyDirectionUi();
      await apiRequest('/set_language', 'POST', { language: next }).catch(() => null);
      if (currentPreview) renderPreview(currentPreview);
      await loadAndRenderHistory();
      await refreshReadiness();
    });
  }

  async function init() {
    if (window.GHI18n && typeof window.GHI18n.init === 'function') {
      await window.GHI18n.init();
      window.GHI18n.applyDom(document);
      updateLangToggleUi();
    }
    try {
      if (typeof chrome !== 'undefined' && chrome.storage && chrome.storage.local) {
        const prefs = await new Promise((res) => {
          chrome.storage.local.get(['gh_preferred_provider'], (items) => {
            void chrome.runtime.lastError;
            res(items || {});
          });
        });
        if (prefs.gh_preferred_provider === 'appsample') {
          activeSource = 'hoyolab';
          activeTarget = 'appsample';
        } else if (prefs.gh_preferred_provider === 'kongying') {
          activeSource = 'hoyolab';
          activeTarget = 'kongying';
        }
      }
    } catch (e) {}
    applyDirectionUi();
    await refreshReadiness();
    await loadAndRenderHistory();
  }

  init();
})();
