'use strict';

const $ = (s) => document.querySelector(s);
const SVG_NS = 'http://www.w3.org/2000/svg';
const EVENTS_PER_PAGE = 100;

const PAGE_TITLES = {
  onboarding: '新手向导',
  providers: '模型厂商',
  integrations: '客户端与网络',
  overview: '调用概览',
  requests: '请求追踪',
  sessions: '会话轨迹',
  settings: '采集与保留',
};

const HARNESS_LABELS = {
  pi: 'pi',
  opencode2: 'OpenCode V2',
  'claude-code': 'Claude Code',
  unknown: '未识别',
};

const STATUS_LABELS = {
  success: '成功',
  failed: '失败',
  partial: '不完整',
  cancelled: '已取消',
  interrupted: '服务中断',
  inflight: '进行中',
  unobserved: '未记录',
};

const state = {
  authenticated: false,
  page: 'onboarding',
  rangeHours: 24,
  setup: null,
  providerFilter: 'all',
  testResults: {},
  offset: 0,
  groups: [],
  sessionOffset: 0,
  sessionSearch: '',
  sessionHarness: '',
  selectedSessionId: null,
  sessionListData: null,
  sessionDetailData: null,
  sessionView: 'conversation',
  sessionSteps: [],
  sessionStepSelection: {},
  inspectorTab: 'request',
  generation: 0,
  toastTimer: null,
  editingProviderId: null,
};

const num = (n) =>
  n == null
    ? '—'
    : new Intl.NumberFormat('zh-CN', {
        notation: n > 999999 ? 'compact' : 'standard',
        maximumFractionDigits: 1,
      }).format(n);
const pct = (n) => (n == null ? '—' : (n * 100).toFixed(1) + '%');
const ms = (n) =>
  n == null ? '—' : n >= 1000 ? (n / 1000).toFixed(2) + ' s' : Math.round(n) + ' ms';
const dateStr = (n) => (n ? new Date(n).toLocaleString('zh-CN', { hour12: false }) : '—');
const timeOnly = (n) =>
  n ? new Date(n).toLocaleTimeString('zh-CN', { hour12: false }) : '—';

function el(tag, cls, text) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text != null) node.textContent = String(text);
  return node;
}

function add(parent, ...children) {
  for (const child of children) {
    if (child != null && child !== false) parent.append(child);
  }
  return parent;
}

function svgEl(tag, attrs, text) {
  const node = document.createElementNS(SVG_NS, tag);
  if (attrs) {
    for (const [k, v] of Object.entries(attrs)) {
      node.setAttribute(k, String(v));
    }
  }
  if (text != null) node.textContent = String(text);
  return node;
}

function btn(label, cls, fn) {
  const node = el('button', cls || 'btn', label);
  node.type = 'button';
  if (fn) node.addEventListener('click', fn);
  return node;
}

function pill(text, kind = '') {
  return el('span', kind ? `pill ${kind}` : 'pill', text);
}

function statusPill(s) {
  const cls = ['failed', 'partial', 'cancelled', 'interrupted'].includes(s)
    ? 'bad'
    : s === 'inflight'
      ? 'pending'
      : s === 'success' ? '' : 'neutral';
  return pill(STATUS_LABELS[s] || s, cls);
}

function toast(message) {
  const node = $('#toast');
  node.textContent = message;
  node.hidden = false;
  clearTimeout(state.toastTimer);
  state.toastTimer = setTimeout(() => {
    node.hidden = true;
  }, 2400);
}

async function copyText(text, okMsg = '已复制到剪贴板') {
  try {
    await navigator.clipboard.writeText(text);
    toast(okMsg);
  } catch {
    toast('浏览器禁止自动复制，请手动选中文本复制');
  }
}

function showError(err) {
  const box = $('#error');
  box.textContent = err?.message || String(err) || '请求未能完成';
  box.hidden = false;
}

function clearError() {
  $('#error').hidden = true;
}

function showLoginGate() {
  state.authenticated = false;
  state.generation++;
  document.body.classList.add('signed-out');
  $('#title').textContent = '连接本机 Loom 工作台';
  if ($('#detail').open) $('#detail').close();
  if ($('#provider-dialog').open) $('#provider-dialog').close();
  $('#login').hidden = false;
  $('#filters').hidden = true;
  $('#quick-sync').hidden = true;
  $('#content').className = 'stage-content';
  $('#content').replaceChildren();
  $('#runtime-storage').textContent = '';
  updateBuildVersion(null);
  updateGatewayPill(null);
}

async function api(path, options = {}) {
  const response = await fetch(path, {
    credentials: 'same-origin',
    ...options,
    headers: {
      'Content-Type': 'application/json',
      ...(options.headers || {}),
    },
  });
  if (response.status === 401) {
    showLoginGate();
    throw new Error('请通过桌面端 Loom.app 或运行 loom console 安全连接本机工作台。');
  }
  const data = await response.json().catch(() => ({}));
  if (!response.ok) {
    throw new Error(data.message || data.error || '请求失败');
  }
  state.authenticated = true;
  document.body.classList.remove('signed-out');
  $('#login').hidden = true;
  return data;
}

function updateGatewayPill(setup) {
  const box = $('#gateway-pill');
  const gateway = setup?.gateway;
  const address = gateway ? `127.0.0.1:${gateway.port}` : '—';
  const status = gateway?.healthy ? `网关运行中 · ${setup.ready_model_count} 个可用模型` : gateway ? '网关未响应' : '等待登录连接';
  $('#gateway-pill-text').textContent = gateway ? address : status;
  box.title = status;
  box.setAttribute('aria-label', status + ' ' + address);
  box.classList.toggle('offline', !gateway?.healthy);
  $('#runtime-dot').classList.toggle('offline', !gateway?.healthy);
  $('#runtime-gateway').textContent = 'Rust Gateway: ' + address;
  $('#quick-sync').hidden = !setup?.ready_model_count;
}

function showStorage(settings) {
  const bytes = (settings.database_bytes / 1048576).toFixed(1);
  $('#runtime-storage').textContent = `SQLite 本地保留: ${bytes} MB / ${settings.retention_days} 天`;
}

function updateBuildVersion(build) {
  const footer = $('#version');
  const short = build?.commit?.slice(0, 8);
  footer.hidden = !build?.version;
  footer.textContent = build?.version
    ? `v${build.version} · ${short || '提交未知'}`
    : '';
  footer.title = build?.version
    ? `提交：${build.commit || '未知'}；构建时间：${build.built_at || '未知'}`
    : '';
}

async function loadSetup() {
  const setup = await api('/api/setup');
  state.setup = setup;
  updateBuildVersion(setup.build);
  updateGatewayPill(setup);
  return setup;
}

function qs(v) {
  return new URLSearchParams(
    Object.entries(v).filter(([, val]) => val !== '' && val != null),
  ).toString();
}

function filters() {
  const to = Date.now();
  return {
    from: to - state.rangeHours * 3600000,
    to,
    provider: $('#provider').value,
    model: $('#model').value,
    harness: $('#harness').value,
  };
}

function syncFilterOptions(groups) {
  const key = new Map(state.groups.map((x) => [`${x.provider}|${x.model}|${x.harness}`, x]));
  for (const g of groups) {
    key.set(`${g.provider}|${g.model}|${g.harness}`, g);
  }
  state.groups = [...key.values()];
  for (const [selector, field, title] of [
    ['#provider', 'provider', '全部供应商 (All Providers)'],
    ['#model', 'model', '全部模型 (All Models)'],
  ]) {
    const select = $(selector);
    const current = select.value;
    select.replaceChildren(new Option(title, ''));
    [...new Set(state.groups.map((x) => x[field]).filter(Boolean))]
      .sort()
      .forEach((v) => select.add(new Option(v, v)));
    if ([...select.options].some((o) => o.value === current)) {
      select.value = current;
    }
  }
}

function tableEl(headers, rows) {
  const t = el('table', 'data-table');
  const head = el('thead');
  const htr = el('tr');
  for (const h of headers) add(htr, el('th', '', h));
  add(head, htr);
  const body = el('tbody');
  for (const row of rows) {
    const tr = el('tr');
    for (const cell of row) {
      add(
        tr,
        add(el('td'), cell instanceof Node ? cell : document.createTextNode(String(cell ?? '—'))),
      );
    }
    add(body, tr);
  }
  return add(t, head, body);
}

function paginationEl(offset, total, limit, onPage) {
  const div = el('div', 'pagination');
  const prev = btn('上一页', 'btn btn-sm', () => onPage(Math.max(0, offset - limit)));
  const next = btn('下一页', 'btn btn-sm', () => onPage(offset + limit));
  prev.disabled = offset === 0;
  next.disabled = offset + limit >= total;
  return add(
    div,
    el('span', '', `共 ${num(total)} 条 · 第 ${Math.floor(offset / limit) + 1} 页`),
    prev,
    next,
  );
}

function makeKeyInput(placeholder) {
  const wrap = el('div', 'key-input-wrap');
  const input = el('input');
  input.type = 'password';
  input.placeholder = placeholder;
  input.setAttribute('aria-label', placeholder);
  input.autocomplete = 'off';
  const eye = btn('显示', 'eye-toggle', () => {
    const hidden = input.type === 'password';
    input.type = hidden ? 'text' : 'password';
    eye.textContent = hidden ? '隐藏' : '显示';
  });
  add(wrap, input, eye);
  return { wrap, input };
}

function renderTestFeedback(pid) {
  const res = state.testResults[pid];
  if (!res) return null;
  const cls = res.ok ? 'ok' : 'bad';
  const box = el('div', `inline-feedback ${cls}`);
  const msg = el(
    'span',
    '',
    `${res.ok ? '✓' : '✗'} ${res.latency_ms != null ? `${res.latency_ms} ms · ` : ''}${res.message}`,
  );
  add(box, msg);
  if (!res.ok && ['connect_failed', 'timeout', 'dns_error', 'tls_error', 'proxy_invalid'].includes(res.category)) {
    add(
      box,
      btn('去配置本机代理 →', 'btn btn-sm', () => navigate('integrations')),
    );
  }
  return box;
}

async function runConnectivityTest(pid, modelId, triggerBtn) {
  if (triggerBtn) {
    triggerBtn.disabled = true;
    triggerBtn.textContent = '检测中…';
  }
  try {
    const res = await api('/api/providers/test', {
      method: 'POST',
      body: JSON.stringify({ provider_id: pid, model_id: modelId || null }),
    });
    state.testResults[pid] = res;
    toast(res.ok ? '连通性检测通过' : '连通性检测发现异常');
    await refresh();
  } catch (e) {
    showError(e);
  } finally {
    if (triggerBtn) {
      triggerBtn.disabled = false;
    }
  }
}

/* ==================== 1. 新手向导 Onboarding ==================== */

function renderClientCard(c) {
  const card = el('div', 'client-card');
  const badge = c.conflict
    ? pill('需人工处理冲突', 'bad')
    : c.synced
      ? pill(`已同步 · ${c.model_count} 个模型`, 'ok')
      : c.installed
        ? pill('待同步', 'warn')
        : pill('未检测到安装', 'neutral');
  add(
    card,
    add(el('div', 'client-card-head'), el('strong', '', c.name), badge),
    el('code', 'small-note', c.config_path),
    c.default_model
      ? el('div', 'small-note', `当前默认模型：${c.default_model}`)
      : null,
    c.conflict ? el('div', 'inline-feedback bad', c.conflict) : el('p', 'small-note', c.note),
  );
  return card;
}

async function renderOnboarding() {
  const setup = await loadSetup();
  const root = el('div', 'page-stack');
  const hasModels = setup.ready_model_count > 0;
  const anySynced = ['pi', 'opencode2', 'claude_code'].some((k) => setup.clients[k]?.synced);

  const stepper = add(
    el('div', 'stepper'),
    add(
      el('div', `step-banner ${hasModels ? 'done' : ''}`),
      el('span', 'step-idx', hasModels ? '✓' : '1'),
      add(
        el('div'),
        el('h3', '', '选择厂商并粘贴 API Key'),
        el('p', 'small-note', hasModels ? `已配置 ${setup.ready_model_count} 个可用模型` : '挑你已有的厂商填 Key，其余直接跳过'),
      ),
    ),
    add(
      el('div', `step-banner ${anySynced ? 'done' : ''}`),
      el('span', 'step-idx', anySynced ? '✓' : '2'),
      add(
        el('div'),
        el('h3', '', '自动同步本地编程工具'),
        el('p', 'small-note', anySynced ? '已写入本机客户端配置（仅引用 hub.key）' : '保存 Key 后自动同步 pi / OpenCode / Claude Code'),
      ),
    ),
    add(
      el('div', `step-banner ${hasModels && anySynced ? 'done' : ''}`),
      el('span', 'step-idx', hasModels && anySynced ? '✓' : '3'),
      add(
        el('div'),
        el('h3', '', '验证连通并开始调用'),
        el('p', 'small-note', '不上传云端，随时可回工作台更换 Key 或切换模型'),
      ),
    ),
  );
  add(root, stepper);

  const intro = add(
    el('div', 'intro-box'),
    add(
      el('div'),
      el('strong', '', '第 1 步：粘贴你拥有的模型厂商 API Key'),
      el(
        'p',
        '',
        '选择你使用的厂商即可。Loom 已填好地址和默认模型，API Key 保存在本机权限为 0600 的私有文件中。',
      ),
    ),
    btn('+ 添加自定义 HTTPS 厂商', 'btn', () => openCustomDialog()),
  );
  add(root, intro);

  const grid = el('div', 'preset-grid');
  for (const p of setup.presets) {
    const card = el('div', `vendor-card ${p.has_key && p.enabled ? 'ready' : ''}`);
    const statusBadge = p.has_key
      ? p.enabled
        ? pill(`已就绪 · ${p.active_model_count} 模型`, '')
        : pill('已保存（当前停用）', 'warn')
      : pill('未配置', 'neutral');

    const head = add(
      el('div', 'vendor-head'),
      add(
        el('div'),
        el('div', 'vendor-title', p.name),
        add(
          el('div', 'vendor-meta'),
          el('span', 'small-note', p.region_hint),
          el('span', 'small-note', '·'),
          el('span', 'small-note', p.billing),
        ),
      ),
      statusBadge,
    );

    const pitfall = el('div', 'pitfall-box', `注意：${p.pitfall_hint}（${p.key_hint}）`);
    const linkRow = el('div', 'vendor-links');
    const getKeyLink = el('a', '', '前往官网获取 Key ↗');
    getKeyLink.href = p.key_url;
    getKeyLink.target = '_blank';
    getKeyLink.rel = 'noopener noreferrer';
    const docLink = el('a', '', '接入文档 ↗');
    docLink.href = p.docs_url;
    docLink.target = '_blank';
    docLink.rel = 'noopener noreferrer';
    add(linkRow, getKeyLink, docLink);

    const { wrap, input } = makeKeyInput(
      p.configured ? '已在本机保存（留空只测连通性，输入新 Key 可更换）' : '在此粘贴 API Key（隐藏输入）',
    );
    const form = el('form', 'key-form');
    const saveBtn = el(
      'button',
      'btn btn-primary',
      p.configured ? '保存 / 测试连通性' : '保存并测试连通性',
    );
    saveBtn.type = 'submit';
    add(form, wrap, saveBtn);

    const localHint = el('div', 'inline-feedback warn');
    localHint.hidden = true;

    form.addEventListener('submit', async (ev) => {
      ev.preventDefault();
      localHint.hidden = true;
      const keyVal = input.value.trim();
      if (!keyVal && !p.configured) {
        localHint.textContent = '请先粘贴 API Key；如果不用这家厂商，直接跳过即可。';
        localHint.hidden = false;
        input.focus();
        return;
      }
      saveBtn.disabled = true;
      saveBtn.textContent = keyVal ? '保存并检测…' : '检测中…';
      try {
        let targetPid = p.provider_id;
        if (keyVal) {
          const saved = await api('/api/providers/preset', {
            method: 'POST',
            body: JSON.stringify({ preset_id: p.id, api_key: keyVal, enabled: true }),
          });
          targetPid = saved.provider_id;
          input.value = '';
          if (saved.sync_warning) toast(saved.sync_warning);
        }
        if (targetPid) {
          const testRes = await api('/api/providers/test', {
            method: 'POST',
            body: JSON.stringify({ provider_id: targetPid }),
          });
          state.testResults[targetPid] = testRes;
          toast(testRes.ok ? `${p.name} 已配置并连通` : `${p.name} 已保存，但连通性待检查`);
        }
        await refresh();
      } catch (err) {
        localHint.textContent = err.message || '保存失败';
        localHint.hidden = false;
      } finally {
        saveBtn.disabled = false;
      }
    });

    add(
      card,
      head,
      pitfall,
      linkRow,
      form,
      localHint,
      p.provider_id ? renderTestFeedback(p.provider_id) : null,
    );
    add(grid, card);
  }
  add(root, grid);

  const clientPanel = el('section', 'panel');
  const clientHead = add(
    el('div', 'section-bar'),
    add(
      el('div'),
      el('h2', '', '第 2 步：AI 编程客户端自动同步'),
      el('p', 'small-note', '保存厂商后自动生成或更新客户端配置，各客户端仅引用本机 hub.key。'),
    ),
    btn('立即同步全部客户端', 'btn btn-primary', async () => {
      try {
        await api('/api/sync', { method: 'POST', body: '{}' });
        toast('已完成本机客户端同步');
        await refresh();
      } catch (err) {
        showError(err);
      }
    }),
  );
  const cgrid = add(
    el('div', 'client-grid'),
    renderClientCard(setup.clients.pi),
    renderClientCard(setup.clients.opencode2),
    renderClientCard(setup.clients.claude_code),
  );
  add(clientPanel, clientHead, el('div', 'section-bar'), cgrid);
  add(root, clientPanel);

  const nextBar = add(
    el('div', 'intro-box'),
    add(
      el('div'),
      el('strong', '', hasModels ? `第 3 步：已就绪（${setup.ready_model_count} 个模型可用）` : '第 3 步：完成任意厂商配置后即可开始使用'),
      el(
        'p',
        '',
        `通用接入地址：OpenAI 兼容 ${setup.gateway.openai_base_url} · Anthropic 原生 ${setup.gateway.anthropic_base_url}`,
      ),
    ),
    add(
      el('div', 'provider-actions'),
      btn('管理厂商与模型明细', 'btn', () => navigate('providers')),
      btn('代理与接入参数', 'btn', () => navigate('integrations')),
      btn('查看调用概览 →', 'btn btn-primary', () => navigate('overview')),
    ),
  );
  add(root, nextBar);
  return root;
}

/* ==================== 2. 模型厂商管理中心 Providers ==================== */

function openCustomDialog(existingProvider = null) {
  const dlg = $('#provider-dialog');
  const form = $('#custom-provider-form');
  form.reset();
  $('#cf-error').hidden = true;
  if (existingProvider) {
    state.editingProviderId = existingProvider.id;
    $('#provider-dialog-title').textContent = `编辑厂商 · ${existingProvider.name}`;
    $('#cf-provider-id').value = existingProvider.id;
    $('#cf-prefix').value = existingProvider.prefix;
    $('#cf-prefix').readOnly = true;
    $('#cf-name').value = existingProvider.name;
    $('#cf-base-url').value = existingProvider.base_url;
    $('#cf-anthropic-url').value = existingProvider.anthropic_base_url || '';
    $('#cf-billing').value = existingProvider.billing || '独立 API 钱包';
    const localModels = (existingProvider.models || []).filter((m) => m.source === 'local');
    $('#cf-models').value = localModels.map((m) => m.id).join(', ');
    $('#cf-reasoning').checked = localModels.some((m) => m.reasoning);
    $('#cf-key-label').textContent = '轮换 API Key（留空表示保留当前已保存密钥）';
    $('#cf-key').placeholder = '留空不修改；粘贴新 Key 则覆盖轮换';
    $('#cf-submit').textContent = '保存修改并同步';
  } else {
    state.editingProviderId = null;
    $('#provider-dialog-title').textContent = '添加自定义 HTTPS 模型厂商';
    $('#cf-provider-id').value = '';
    $('#cf-prefix').readOnly = false;
    $('#cf-billing').value = '独立 API 钱包';
    $('#cf-key-label').textContent = 'API Key（仅保存在本机 0600 私有文件中）';
    $('#cf-key').placeholder = '粘贴推理 API Key';
    $('#cf-submit').textContent = '保存并同步客户端';
  }
  dlg.showModal();
}

function renderConfiguredProviderCard(p) {
  const card = el('article', 'provider-card');
  const badges = add(
    el('div', 'vendor-meta'),
    pill(`hub/${p.prefix}/*`, 'neutral'),
    pill(p.billing, 'neutral'),
    p.anthropic_supported ? pill('支持 Anthropic 原生', '') : null,
    p.has_key ? pill('Key 已安全保存', '') : pill('缺少 Key 文件', 'bad'),
    p.enabled ? pill(`已启用 · ${p.active_model_count} 模型`, '') : pill('已停用', 'warn'),
  );

  const modelSelect = el('select');
  modelSelect.setAttribute('aria-label', `${p.name} 测试模型`);
  for (const m of p.models.filter((x) => x.enabled)) {
    modelSelect.add(new Option(`${m.name} (${m.id})`, m.id));
  }
  if (!modelSelect.options.length && p.models.length) {
    modelSelect.add(new Option(p.models[0].id, p.models[0].id));
  }

  const testBtn = btn('测试连通性', 'btn btn-sm', () =>
    runConnectivityTest(p.id, modelSelect.value, testBtn),
  );
  const toggleBtn = btn(
    p.enabled ? '停用' : '启用',
    'btn btn-sm',
    async () => {
      try {
        await api('/api/providers/update', {
          method: 'POST',
          body: JSON.stringify({ provider_id: p.id, enabled: !p.enabled }),
        });
        toast(p.enabled ? `已停用 ${p.name}` : `已启用 ${p.name}`);
        await refresh();
      } catch (err) {
        showError(err);
      }
    },
  );
  const editBtn = !p.preset_id
    ? btn('编辑路由', 'btn btn-sm', () => openCustomDialog(p))
    : null;
  const delBtn = btn('删除', 'btn btn-sm btn-danger', async () => {
    if (!confirm(`确定移除「${p.name}」吗？旧配置与本机密钥将自动备份到 backups 目录。`)) {
      return;
    }
    try {
      await api('/api/providers/delete', {
        method: 'POST',
        body: JSON.stringify({ provider_id: p.id }),
      });
      delete state.testResults[p.id];
      toast(`已移除 ${p.name}`);
      await refresh();
    } catch (err) {
      showError(err);
    }
  });

  const sdkUrlRow = p.provider_base_url
    ? add(
        el('div', 'vendor-meta'),
        el('span', 'small-note mono', `本机 SDK 通道: ${p.provider_base_url}`),
        btn('复制通道地址', 'btn btn-sm', () =>
          copyText(p.provider_base_url, `已复制 ${p.provider_base_url}`),
        ),
      )
    : null;

  const head = add(
    el('div', 'provider-card-head'),
    add(
      el('div'),
      el('h3', 'vendor-title', p.name),
      el('div', 'small-note mono', p.base_url),
      sdkUrlRow,
      badges,
    ),
    add(el('div', 'provider-actions'), modelSelect, testBtn, toggleBtn, editBtn, delBtn),
  );

  // Key rotation + bundled toggle
  const subrow = el('div', 'provider-subrow');
  const { wrap, input: rotateInput } = makeKeyInput('输入新 API Key 覆盖轮换（旧 Key 自动备份）');
  const rotateForm = el('form', 'key-form');
  const rotateBtn = el('button', 'btn btn-sm btn-primary', '更换 Key');
  rotateBtn.type = 'submit';
  add(rotateForm, wrap, rotateBtn);
  rotateForm.addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const k = rotateInput.value.trim();
    if (!k) {
      toast('请先粘贴新的 API Key');
      rotateInput.focus();
      return;
    }
    rotateBtn.disabled = true;
    try {
      await api('/api/providers/update', {
        method: 'POST',
        body: JSON.stringify({ provider_id: p.id, api_key: k }),
      });
      rotateInput.value = '';
      toast(`已安全更换 ${p.name} 的 API Key`);
      await refresh();
    } catch (err) {
      showError(err);
    } finally {
      rotateBtn.disabled = false;
    }
  });
  add(subrow, rotateForm);

  if (p.supports_bundled_catalog) {
    const label = el('label', 'inline-check');
    const cb = el('input');
    cb.type = 'checkbox';
    cb.checked = p.include_bundled_models;
    cb.addEventListener('change', async () => {
      try {
        await api('/api/providers/update', {
          method: 'POST',
          body: JSON.stringify({
            provider_id: p.id,
            include_bundled_models: cb.checked,
          }),
        });
        toast(cb.checked ? '已开启公共目录补充' : '已仅保留本机自定义模型');
        await refresh();
      } catch (err) {
        showError(err);
      }
    });
    add(label, cb, el('span', '', '自动补充公共目录模型'));
    add(subrow, label);
  }

  // Models disclosure
  const modelsBox = el('details', 'models-box');
  add(
    modelsBox,
    el(
      'summary',
      'models-summary',
      `模型目录明细（共 ${p.models.length} 个 · 已启用 ${p.active_model_count} 个）`,
    ),
  );
  const tableWrap = el('div', 'models-table-wrap');
  const rows = p.models.map((m) => {
    const toggle = btn(
      m.enabled ? '停用' : '启用',
      'btn btn-sm',
      async () => {
        try {
          await api('/api/providers/update', {
            method: 'POST',
            body: JSON.stringify({
              provider_id: p.id,
              toggle_model: { id: m.id, enabled: !m.enabled },
            }),
          });
          await refresh();
        } catch (err) {
          showError(err);
        }
      },
    );
    const remove =
      m.source === 'local'
        ? btn('移除', 'btn btn-sm btn-danger', async () => {
            try {
              await api('/api/providers/update', {
                method: 'POST',
                body: JSON.stringify({ provider_id: p.id, remove_model_id: m.id }),
              });
              toast(`已移除模型 ${m.id}`);
              await refresh();
            } catch (err) {
              showError(err);
            }
          })
        : el('span', 'small-note', '公共目录');
    return [
      el('span', 'mono', `${p.prefix}/${m.id}`),
      m.name,
      `${num(m.contextWindow)} / ${num(m.maxTokens)}`,
      m.reasoning ? pill('支持思考', '') : pill('标准', 'neutral'),
      m.enabled ? pill('启用', '') : pill('停用', 'warn'),
      add(el('div', 'provider-actions'), toggle, remove),
    ];
  });
  add(
    tableWrap,
    tableEl(['客户端模型 ID', '名称', '上下文 / 输出上限', '思考能力', '状态', '操作'], rows),
  );

  // Add model mini-form
  const addForm = el('form', 'add-model-row');
  const idInput = el('input');
  idInput.type = 'text';
  idInput.placeholder = '新增模型 ID（如 glm-5.3）';
  idInput.required = true;
  const nameInput = el('input');
  nameInput.type = 'text';
  nameInput.placeholder = '显示名称（可选）';
  const maxInput = el('input');
  maxInput.type = 'number';
  maxInput.min = '1';
  maxInput.value = '8192';
  maxInput.setAttribute('aria-label', '最大输出 Token');
  const reasonWrap = el('label', 'inline-check');
  const reasonCb = el('input');
  reasonCb.type = 'checkbox';
  reasonCb.checked = true;
  add(reasonWrap, reasonCb, el('span', '', '支持思考'));
  const addBtn = el('button', 'btn btn-sm btn-primary', '+ 添加模型');
  addBtn.type = 'submit';
  add(addForm, idInput, nameInput, maxInput, reasonWrap, addBtn);
  addForm.addEventListener('submit', async (ev) => {
    ev.preventDefault();
    try {
      await api('/api/providers/update', {
        method: 'POST',
        body: JSON.stringify({
          provider_id: p.id,
          add_model: {
            id: idInput.value.trim(),
            name: nameInput.value.trim() || idInput.value.trim(),
            maxTokens: Number(maxInput.value) || 8192,
            reasoning: reasonCb.checked,
          },
        }),
      });
      toast('已添加模型并同步客户端');
      await refresh();
    } catch (err) {
      showError(err);
    }
  });

  add(modelsBox, tableWrap, addForm);
  add(card, head, subrow, renderTestFeedback(p.id), modelsBox);
  return card;
}

async function renderProviders() {
  const setup = await loadSetup();
  const root = el('div', 'page-stack');
  const configured = setup.providers || [];
  const unconfigured = (setup.presets || []).filter((p) => !p.configured);

  const tabs = el('div', 'filter-tabs');
  for (const [id, label] of [
    ['all', `全部 (${configured.length + unconfigured.length})`],
    ['configured', `已配置 (${configured.length})`],
    ['unconfigured', `未配置预设 (${unconfigured.length})`],
  ]) {
    const b = btn(label, `filter-tab ${state.providerFilter === id ? 'active' : ''}`, () => {
      state.providerFilter = id;
      refresh();
    });
    add(tabs, b);
  }

  const bar = add(
    el('div', 'section-bar'),
    add(el('div', 'section-bar-left'), tabs),
    add(
      el('div', 'provider-actions'),
      btn('打开新手引导', 'btn', () => navigate('onboarding')),
      btn('+ 添加自定义 HTTPS 厂商', 'btn btn-primary', () => openCustomDialog()),
    ),
  );
  add(root, bar);

  if (state.providerFilter !== 'unconfigured') {
    const stack = el('div', 'provider-stack');
    if (configured.length) {
      for (const p of configured) {
        add(stack, renderConfiguredProviderCard(p));
      }
    } else {
      add(
        stack,
        add(
          el('div', 'panel empty'),
          el('p', '', '尚未配置任何模型厂商。'),
          btn('前往新手向导一键填写 API Key →', 'btn btn-primary', () => navigate('onboarding')),
        ),
      );
    }
    add(root, stack);
  }

  if (state.providerFilter !== 'configured' && unconfigured.length) {
    const sec = el('section', 'panel');
    add(sec, el('h2', '', '更多可一键接入的预设厂商'));
    const grid = el('div', 'preset-grid');
    for (const p of unconfigured) {
      const card = el('div', 'vendor-card');
      const { wrap, input } = makeKeyInput(`粘贴 ${p.name} API Key`);
      const form = el('form', 'key-form');
      const submit = el('button', 'btn btn-primary', '添加');
      submit.type = 'submit';
      add(form, wrap, submit);
      form.addEventListener('submit', async (ev) => {
        ev.preventDefault();
        if (!input.value.trim()) {
          input.focus();
          return;
        }
        submit.disabled = true;
        try {
          const saved = await api('/api/providers/preset', {
            method: 'POST',
            body: JSON.stringify({ preset_id: p.id, api_key: input.value.trim(), enabled: true }),
          });
          toast(`已添加 ${p.name}`);
          if (saved.provider_id) {
            state.testResults[saved.provider_id] = await api('/api/providers/test', {
              method: 'POST',
              body: JSON.stringify({ provider_id: saved.provider_id }),
            });
          }
          await refresh();
        } catch (err) {
          showError(err);
        } finally {
          submit.disabled = false;
        }
      });
      const link = el('a', 'small-note', '前往官网获取 Key ↗');
      link.href = p.key_url;
      link.target = '_blank';
      link.rel = 'noopener noreferrer';
      add(
        card,
        add(el('div', 'vendor-head'), el('strong', '', p.name), pill(p.region_hint, 'neutral')),
        el('div', 'small-note', `${p.key_hint} · ${p.pitfall_hint}`),
        link,
        form,
      );
      add(grid, card);
    }
    add(sec, grid);
    add(root, sec);
  }

  return root;
}

/* ==================== 3. 客户端同步与网络 Integrations ==================== */

async function renderIntegrations() {
  const setup = await loadSetup();
  const root = el('div', 'page-stack');

  const clientPanel = el('section', 'panel');
  add(
    clientPanel,
    add(
      el('div', 'section-bar'),
      add(
        el('div'),
        el('h2', '', '本地 AI 编程客户端同步'),
        el('p', 'small-note', 'Loom 后台每 2 秒也会自动检查配置变更并保持同步；保留你原有的 OAuth、主题与权限模式。'),
      ),
      btn('立即同步全部客户端', 'btn btn-primary', async () => {
        try {
          await api('/api/sync', { method: 'POST', body: '{}' });
          toast('已完成全部客户端同步');
          await refresh();
        } catch (err) {
          showError(err);
        }
      }),
    ),
    el('div', 'section-bar'),
    add(
      el('div', 'client-grid'),
      renderClientCard(setup.clients.pi),
      renderClientCard(setup.clients.opencode2),
      renderClientCard(setup.clients.claude_code),
    ),
  );
  add(root, clientPanel);

  const twoCol = el('div', 'two-col');

  // Outbound Proxy Card
  const proxyPanel = el('section', 'panel');
  const proxyOn = setup.proxy?.configured;
  const proxyInput = el('input');
  proxyInput.type = 'url';
  proxyInput.id = 'proxy-url-input';
  proxyInput.setAttribute('aria-label', '本机出站代理地址');
  proxyInput.placeholder = '例如：http://127.0.0.1:7890';
  proxyInput.autocomplete = 'off';

  const quickPorts = el('div', 'chip-row');
  for (const [label, url] of [
    ['Clash / Mihomo (:7890)', 'http://127.0.0.1:7890'],
    ['Surge (:6152)', 'http://127.0.0.1:6152'],
    ['V2Ray / Sing-box (:10808)', 'http://127.0.0.1:10808'],
  ]) {
    add(
      quickPorts,
      btn(label, 'btn btn-sm', () => {
        proxyInput.value = url;
        proxyInput.focus();
      }),
    );
  }

  const proxyForm = el('form', 'key-form');
  const saveProxyBtn = el('button', 'btn btn-primary', '保存持久代理');
  saveProxyBtn.type = 'submit';
  const offProxyBtn = btn('恢复直连', 'btn', async () => {
    try {
      await api('/api/proxy', { method: 'POST', body: JSON.stringify({ url: 'off' }) });
      proxyInput.value = '';
      toast('已切换为直连模式');
      await refresh();
    } catch (err) {
      showError(err);
    }
  });
  offProxyBtn.disabled = !proxyOn;
  add(proxyForm, proxyInput, saveProxyBtn, offProxyBtn);
  proxyForm.addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const url = proxyInput.value.trim();
    if (!url) {
      proxyInput.focus();
      return;
    }
    try {
      await api('/api/proxy', { method: 'POST', body: JSON.stringify({ url }) });
      proxyInput.value = '';
      toast('已保存持久代理，下一条请求立即生效');
      await refresh();
    } catch (err) {
      showError(err);
    }
  });

  add(
    proxyPanel,
    add(
      el('div', 'client-card-head'),
      el('h2', '', '本机出站网络与代理'),
      proxyOn ? pill('已启用持久代理', '') : pill('当前直连', 'neutral'),
    ),
    el(
      'p',
      'small-note',
      '为保证自启动后台守护进程稳定工作，Loom 显式忽略终端 HTTP_PROXY 环境变量。需要经本地代理访问海外厂商时，请在此保存固定端口（不接受含用户名密码的代理地址，且不回显完整 URL）。',
    ),
    el('div', 'section-bar'),
    quickPorts,
    proxyForm,
  );

  // Universal Endpoint Guide Card
  const endpointPanel = el('section', 'panel');
  const firstProvider = (setup.providers || []).find((p) => p.enabled && p.active_model_count > 0);
  const firstModel = firstProvider?.models?.find((m) => m.enabled);
  const sampleModelId = firstProvider && firstModel
    ? `${firstProvider.prefix}/${firstModel.id}`
    : 'deepseek/deepseek-flash';

  const kv = el('dl', 'kv-list');
  const addKv = (k, val, copyable = true) => {
    add(kv, el('dt', '', k));
    const dd = el('dd');
    add(dd, el('code', '', val));
    if (copyable) add(dd, btn('复制', 'btn btn-sm', () => copyText(val)));
    add(kv, dd);
  };
  addKv('OpenAI Base URL', setup.gateway.openai_base_url);
  addKv('Anthropic Base URL', setup.gateway.anthropic_base_url);
  addKv('示例模型 ID', sampleModelId);
  addKv('本机入口密钥位置', setup.hub_key_hint, false);

  add(
    endpointPanel,
    el('h2', '', '其他客户端通用接入参数'),
    el('p', 'small-note', '任何支持 OpenAI 或 Anthropic 接口的工具（如 Cursor、OpenClaw 等），填入以下本机回环地址与 hub.key 内容即可复用全部已配置模型。'),
    el('div', 'section-bar'),
    kv,
  );

  add(twoCol, proxyPanel, endpointPanel);
  add(root, twoCol);

  const appCard = el('section', 'panel');
  add(
    appCard,
    add(
      el('div', 'client-card-head'),
      el('h2', '', '桌面端与终端命令行辅助'),
      setup.desktop_app?.supported
        ? setup.desktop_app.installed
          ? pill('macOS Loom.app 已安装', '')
          : pill('macOS 支持桌面应用', 'warn')
        : pill('当前为 Linux 环境', 'neutral'),
    ),
    el(
      'p',
      'small-note',
      setup.desktop_app?.supported
        ? '在 macOS 上可通过 ~/Applications/Loom.app 在状态栏快速开关后台服务并免命令直达此工作台；也可在终端运行 `loom` 打开交互菜单或 `loom doctor --ping` 一键体检。'
        : '随时可在终端运行 `loom` 进入交互式控制菜单、`loom doctor --ping` 实测厂商连通性，或运行 `loom console` 打开此页面。',
    ),
  );
  add(root, appCard);

  return root;
}

/* ==================== 4. 流量概览 Overview ==================== */

// An absent bucket had no requests. A populated bucket with missing usage is unknown.
function chartBuckets(series, bucketMs, range) {
  const byTime = new Map(series.map((bucket) => [bucket.timestamp, bucket]));
  const buckets = [];
  for (let t = Math.floor(range.from / bucketMs) * bucketMs; t < range.to; t += bucketMs) {
    buckets.push(byTime.get(t) || {
      timestamp: t, requests: 0, input_tokens: 0, output_tokens: 0, cache_read_tokens: 0,
    });
  }
  return buckets;
}

function totalTokens(metrics) {
  if (metrics.input_tokens == null && metrics.output_tokens == null) return null;
  return (metrics.input_tokens ?? 0) + (metrics.output_tokens ?? 0);
}

const compact = new Intl.NumberFormat('en', { notation: 'compact', maximumFractionDigits: 2 });
const compactCount = (value) => value == null ? '—' : value < 10000 ? num(value) : compact.format(value);

// Break a line at an unreported sample instead of drawing a zero or connecting across the gap.
function pointRuns(values, left, right, top, bottom, maximum) {
  const runs = [];
  let run = [];
  values.forEach((value, i) => {
    if (value == null) {
      run = [];
      return;
    }
    if (!run.length) runs.push(run);
    const x = left + i * (right - left) / Math.max(1, values.length - 1);
    const y = bottom - (value / maximum) * (bottom - top);
    run.push([+x.toFixed(2), +y.toFixed(2)]);
  });
  return runs;
}

function drawSeries(svg, runs, color, width, fill = null, dashed = false) {
  for (const run of runs) {
    if (run.length === 1) {
      svg.append(svgEl('circle', { cx: run[0][0], cy: run[0][1], r: 2, fill: color }));
      continue;
    }
    const points = run.join(' ');
    if (fill) {
      svg.append(svgEl('polygon', {
        points: `${run[0][0]},120 ${points} ${run[run.length - 1][0]},120`, fill,
      }));
    }
    const line = svgEl('polyline', { points, fill: 'none', stroke: color, 'stroke-width': width });
    if (dashed) line.setAttribute('stroke-dasharray', '3 3');
    svg.append(line);
  }
}

function tokenChart(buckets, bucketMs) {
  const fields = [
    ['input_tokens', 'var(--c-blue)', 1.8, 'rgba(72,143,214,0.18)'],
    ['output_tokens', 'var(--c-yellow)', 1.6, 'rgba(230,193,71,0.15)'],
    ['cache_read_tokens', 'var(--accent)', 1.5, null],
  ];
  const observed = fields.filter(([key]) => buckets.some((b) => b.requests && b[key] != null));
  if (!observed.length) return el('div', 'empty', '当前时间段暂无已报告的 Token 用量');
  const chart = svgEl('svg', {
    class: 'chart-svg', role: 'img',
    'aria-label': '各时间段的输入 Token、输出 Token 和缓存读取 Token，缺失的用量留空',
  });
  const plot = svgEl('svg', { width: '100%', height: '100%', viewBox: '0 0 700 160', preserveAspectRatio: 'none' });
  chart.append(plot);
  const max = Math.max(1, ...buckets.flatMap((b) => observed.map(([key]) => b[key] ?? 0)));
  for (let i = 0; i < 3; i++) {
    const y = 20 + 50 * i;
    plot.append(svgEl('line', { x1: 40, x2: 690, y1: y, y2: y, stroke: 'var(--rule-subtle)' }));
    chart.append(svgEl('text', { x: '4.6%', y: y + 3, 'text-anchor': 'end', class: 'axis-label value-tick' },
      compactCount(Math.round(max * (1 - i / 2)))));
  }
  for (const [key, color, width, fill] of observed) {
    drawSeries(plot, pointRuns(buckets.map((b) => b[key]), 40, 670, 20, 120, max), color, width, fill, key === 'cache_read_tokens');
  }
  const format = new Intl.DateTimeFormat('zh-CN', bucketMs >= 86400000
    ? { month: 'numeric', day: 'numeric' } : { hour: '2-digit', minute: '2-digit', hour12: false });
  const last = buckets.length - 1;
  for (const [tick, i] of [...new Set(Array.from({ length: 7 }, (_, n) => Math.round(n * last / 6)))].entries()) {
    const x = 40 + (i / Math.max(last, 1)) * 630;
    chart.append(svgEl('text', { x: x / 7 + '%', y: 146, class: tick % 2 ? 'axis-label minor-tick' : 'axis-label' },
      i === last ? '现在' : format.format(buckets[i].timestamp)));
  }
  const step = 630 / Math.max(last, 1);
  buckets.forEach((b, i) => {
    const hit = svgEl('rect', { x: 40 + step * (i - .5), y: 20, width: step, height: 100, fill: 'transparent' });
    hit.append(svgEl('title', {}, `${dateStr(b.timestamp)} · 输入 ${num(b.input_tokens)} / 输出 ${num(b.output_tokens)} / 缓存读取 ${num(b.cache_read_tokens)} Tokens`));
    plot.append(hit);
  });
  return chart;
}

function fillMetric(card, value, badge, description, samples) {
  card.querySelector('.metric-value').textContent = value;
  card.querySelector('.metric-badge').textContent = badge;
  card.title = description;
  card.append(el('span', 'visually-hidden', description));
  const spark = card.querySelector('.sparkline-svg');
  drawSeries(spark, pointRuns(samples, 2, 74, 3, 22, Math.max(1, ...samples.map((v) => v ?? 0))), 'currentColor', 1.8);
}

function renderProviderShares(root, groups) {
  const providers = new Map();
  for (const group of groups) {
    const key = group.provider || '未路由';
    const count = totalTokens(group);
    if (!providers.has(key)) providers.set(key, null);
    if (count != null) providers.set(key, (providers.get(key) ?? 0) + count);
  }
  const sorted = [...providers].sort((a, b) => (b[1] ?? -1) - (a[1] ?? -1));
  const total = sorted.reduce((sum, [, count]) => sum + (count ?? 0), 0);
  root.querySelector('.provider-count').textContent = `${num(providers.size)} 个活跃端点`;
  const list = root.querySelector('.provider-list');
  if (!sorted.length) list.append(el('div', 'empty', '暂无供应商调用记录'));
  for (const [provider, count] of sorted) {
    const share = count != null && total > 0 ? count / total : null;
    const bar = el('progress', 'provider-bar');
    bar.max = 1;
    bar.value = share ?? 0;
    bar.setAttribute('aria-hidden', 'true');
    const name = el('span', 'provider-name', provider);
    name.title = provider;
    list.append(add(el('div', 'provider-row'), name, bar, el('span', 'provider-amount', compactCount(count)),
      el('span', 'provider-share', share == null ? '—' : Math.round(share * 100) + '%')));
  }
}

async function renderOverview(range) {
  const data = await api('/api/overview?' + qs(range));
  syncFilterOptions(data.groups);
  const s = data.summary;
  const root = $('#overview-template').content.cloneNode(true);
  const buckets = chartBuckets(data.series, data.bucket_ms, range);
  const cards = root.querySelectorAll('.metric-card');
  const series = (key) => buckets.map((b) => b[key] ?? null);
  fillMetric(cards[0], compactCount(totalTokens(s)), `已观测 ${num(s.usage_observed)}/${num(s.requests)}`,
    `输入 ${num(s.input_tokens)} / 输出 ${num(s.output_tokens)} Tokens`,
    totalTokens(s) == null ? [] : buckets.map(totalTokens));
  fillMetric(cards[1], num(s.requests), `成功 ${num(s.success)}`, `成功 ${num(s.success)} · 异常 ${num(s.errors)}`,
    s.requests ? series('requests') : []);
  fillMetric(cards[2], pct(s.cache_hit_rate), `已观测 ${num(s.cache_observed)} 次`,
    `缓存读取 ${num(s.cache_read_tokens)} / 写入 ${num(s.cache_write_tokens)} Tokens`, series('cache_hit_rate'));
  fillMetric(cards[3], ms(s.avg_ttft_ms), `耗时 P50 ${ms(data.p50_duration_ms)}`,
    `请求总耗时 P50 ${ms(data.p50_duration_ms)} · P95 ${ms(data.p95_duration_ms)}`, series('avg_ttft_ms'));
  root.querySelector('.chart-container').append(tokenChart(buckets, data.bucket_ms));
  renderProviderShares(root, data.groups);

  const body = root.querySelector('tbody');
  for (const g of data.groups) {
    const tagClass = { pi: 'pi', opencode2: 'opencode', 'claude-code': 'claude-code' }[g.harness] || '';
    const link = btn(g.provider && g.model ? '查看轨迹 ↗' : '查看相关请求 ↗', 'link-mono', () => {
      $('#provider').value = g.provider || '';
      $('#model').value = g.model || '';
      $('#harness').value = g.harness || '';
      navigate('requests');
    });
    const row = el('tr');
    const model = el('td', '', g.model || '未识别');
    model.title = g.provider || '未路由';
    const requests = el('td', '', num(g.requests));
    requests.title = `成功 ${num(g.success)} · 异常 ${num(g.errors)}`;
    const cache = el('td', 'cache-rate', pct(g.cache_hit_rate));
    cache.title = `缓存读取 ${num(g.cache_read_tokens)} / 写入 ${num(g.cache_write_tokens)} Tokens`;
    const latency = el('td', '', ms(g.avg_duration_ms));
    latency.title = `平均首 Token 延迟 ${ms(g.avg_ttft_ms)}`;
    body.append(add(row, add(el('td'), el('span', 'harness-tag ' + tagClass, HARNESS_LABELS[g.harness] || g.harness)),
      model, requests, el('td', '', `${compactCount(g.input_tokens)} / ${compactCount(g.output_tokens)}`),
      cache, latency, add(el('td', 'align-end'), link)));
  }
  if (!data.groups.length) {
    const cell = el('td', 'empty', '当前筛选条件下暂无网关请求');
    cell.colSpan = 7;
    body.append(add(el('tr'), cell));
  }
  return root;
}

/* ==================== 5. 请求记录 Requests ==================== */

function timingBarSvg(waitMs, totalMs, isErr = false) {
  const svg = svgEl('svg', {
    viewBox: '0 0 1000 14',
    preserveAspectRatio: 'none',
    class: 'timing-svg',
    role: 'img',
    'aria-label': `首 Token 等待 ${ms(waitMs)}，总计 ${ms(totalMs)}`,
  });
  svg.append(svgEl('rect', { x: 0, y: 0, width: 1000, height: 14, rx: 4, class: 'svg-track-bg' }));
  if (totalMs && totalMs > 0) {
    const ratio = Math.min(1000, Math.max(4, Math.round(((waitMs || totalMs) / totalMs) * 1000)));
    svg.append(
      svgEl('rect', {
        x: 0,
        y: 0,
        width: ratio,
        height: 14,
        rx: 4,
        class: isErr ? 'svg-err-bar' : 'svg-wait-bar',
      }),
    );
  }
  return svg;
}

function showDetail(title, content) {
  $('#detail-title').textContent = title;
  $('#detail-content').replaceChildren(content);
  if (!$('#detail').open) $('#detail').showModal();
}

function rawFold(title, data, open = false) {
  const d = el('details', 'fold');
  d.open = open;
  const text = typeof data === 'string' ? data : JSON.stringify(data, null, 2);
  return add(
    d,
    el('summary', '', title),
    add(el('div', 'section-bar'), el('span'), btn('复制 JSON', 'btn btn-sm', () => copyText(text))),
    el('pre', 'code-block', text),
  );
}

async function openRequestDetail(id) {
  try {
    const r = await api('/api/requests/' + encodeURIComponent(id));
    const root = el('div', 'page-stack');
    const kv = el('dl', 'kv-list');
    for (const [k, v] of [
      ['供应商 / 模型', `${r.provider || '—'} / ${r.model || '—'}`],
      ['Harness / 协议', `${r.harness} / ${r.protocol}${r.streaming ? ' · SSE' : ''}`],
      ['状态 / HTTP', `${STATUS_LABELS[r.status] || r.status} / ${r.http}`],
      ['开始 / 总耗时', `${dateStr(r.started)} / ${ms(r.duration_ms)}`],
      ['输入 / 输出 Tokens', `${num(r.usage?.input)} / ${num(r.usage?.output)}`],
      ['缓存读 / 写', `${num(r.usage?.cache_read)} / ${num(r.usage?.cache_write)}`],
      ['首字节 / 首 Token', `${ms(r.first_byte_ms)} / ${ms(r.ttft_ms)}`],
    ]) {
      add(kv, el('dt', '', k), el('dd', 'mono', v));
    }
    add(root, kv);

    if (r.duration_ms != null) {
      add(root, timingBarSvg(r.ttft_ms, r.duration_ms, r.status !== 'success'));
    }
    if (r.session) {
      add(
        root,
        btn('跳转到所属会话轨迹 →', 'btn btn-primary btn-sm', () => {
          $('#detail').close();
          openSession(r.session, r.harness);
        }),
      );
    }
    if (r.error) add(root, el('div', 'inline-feedback bad', r.error));
    if (r.truncated || r.parse_errors) {
      add(
        root,
        el(
          'p',
          'small-note',
          `观测正文${r.truncated ? '超过 16 MiB 保留上限，已标记截断' : ''} · 解析异常 ${r.parse_errors}，推理原始字节仍原样透传。`,
        ),
      );
    }

    const stages = el('div', 'stages-row');
    for (const s of r.spans || []) {
      add(stages, el('span', 'stage-chip', `${s.stage} · ${ms(s.ms)}`));
    }
    add(
      root,
      stages,
      rawFold('客户端 → Loom', r.request, true),
      rawFold('Loom → 上游（凭据已剥离）', r.forwarded),
      rawFold('上游 → 客户端 · 完整响应 / SSE 事件', r.response),
    );
    showDetail(r.id, root);
  } catch (err) {
    showError(err);
  }
}

async function renderRequests(f) {
  const v = await api('/api/requests?' + qs({ ...f, offset: state.offset }));
  const panel = el('section', 'table-panel');
  add(
    panel,
    add(el('div', 'table-header-wrap'), el('h2', 'panel-title', '请求追踪'),
      el('span', 'provider-count', `共 ${num(v.total)} 条`)),
    v.items.length
      ? add(el('div', 'table-scroll'), tableEl(
          ['时间', '模型', '供应商', 'Harness', '状态', '输入 / 输出', '耗时', '所属会话'],
          v.items.map((r) => [
            dateStr(r.started),
            btn(r.model || r.id, 'link-btn mono', () => openRequestDetail(r.id)),
            r.provider || '未路由',
            HARNESS_LABELS[r.harness] || r.harness,
            statusPill(r.status),
            `${num(r.input)} / ${num(r.output)}`,
            ms(r.duration_ms),
            r.session
              ? btn('打开轨迹 →', 'link-btn', () => openSession(r.session, r.harness))
              : el('span', 'small-note', '未关联'),
          ]),
        ))
      : el('div', 'empty', '当前筛选条件下暂无网关请求'),
    paginationEl(state.offset, v.total, 50, (next) => {
      state.offset = next;
      refresh();
    }),
  );
  return panel;
}

/* ==================== 6. 三栏会话轨迹工作台 Sessions ==================== */

function openSession(id, harness) {
  state.sessionHarness = harness || '';
  state.sessionSearch = id.slice(id.indexOf(':') + 1);
  state.sessionOffset = 0;
  state.selectedSessionId = id;
  navigate('sessions');
}

function extractReadablePayload(v) {
  if (!v) return '';
  const m = v.message || v;
  if (typeof m.content === 'string') return m.content;
  if (typeof v.text === 'string') return v.text;
  const parts = m.content || m.parts || v.parts;
  if (Array.isArray(parts)) {
    return parts
      .map((p) => {
        if (p.type === 'text') return p.text || '';
        if (p.type === 'thinking' || p.type === 'reasoning') {
          return '【思考】\n' + (p.thinking || p.text || '');
        }
        if (p.type === 'tool' && p.state) {
          const s = p.state;
          const out = Array.isArray(s.content)
            ? s.content.map((x) => x.text || JSON.stringify(x)).join('\n')
            : typeof s.content === 'string'
              ? s.content
              : JSON.stringify(s.content ?? s.error ?? null, null, 2);
          return `【工具 ${p.name || ''} · ${s.status || ''}】\n输入:\n${JSON.stringify(s.input ?? {}, null, 2)}\n结果:\n${out}`;
        }
        if (['tool_use', 'toolCall', 'tool', 'tool-call'].includes(p.type)) {
          return `【调用工具 ${p.name || p.toolName || p.tool || ''}】\n${JSON.stringify(
            p.input || p.arguments || p.state || p,
            null,
            2,
          )}`;
        }
        if (['tool_result', 'toolResult', 'tool-result'].includes(p.type)) {
          return `【工具返回】\n${JSON.stringify(p.content ?? p.output ?? p, null, 2)}`;
        }
        return JSON.stringify(p, null, 2);
      })
      .filter(Boolean)
      .join('\n\n');
  }
  return JSON.stringify(v, null, 2);
}

function buildSessionSteps(detail) {
  const events = detail.events || [];
  const requests = detail.requests || [];
  const byResponse = new Map();
  for (const r of requests) {
    if (r.response_id) byResponse.set(r.response_id, byResponse.has(r.response_id) ? null : r);
  }

  if (!events.length && requests.length) {
    return requests.map((r, i) => ({
      index: i + 1,
      kind: 'model',
      title: `网关请求 · ${r.model || r.id}`,
      role: 'gateway',
      timestamp: r.started,
      status: r.status,
      model: r.model || '未识别模型',
      text: `输入 ${num(r.input)} / 输出 ${num(r.output)} / 缓存读 ${num(r.cache_read)} Tokens`,
      requestId: r.id,
      linkedRequest: r,
      raw: r,
    }));
  }

  return events.map((e, i) => {
    const p = e.payload || {};
    const role = p.message?.role || e.kind || 'event';
    const text = extractReadablePayload(p);
    const parts = p.message?.content || p.message?.parts || p.parts || [];
    const hasTool =
      e.kind.includes('tool') ||
      role === 'toolResult' ||
      (Array.isArray(parts) &&
        parts.some((x) =>
          ['tool_use', 'toolCall', 'tool', 'tool-call', 'tool_result', 'toolResult', 'tool-result'].includes(
            x.type,
          ),
        ));
    const linkedRequest = byResponse.get(e.response_id);
    const title =
      role === 'user'
        ? '用户输入'
        : hasTool
          ? `工具交互 (${role})`
          : role === 'assistant'
            ? `模型响应${linkedRequest?.model ? ' · ' + linkedRequest.model : ''}`
            : `事件 · ${e.kind}`;

    return {
      index: detail.offset + i + 1,
      kind: hasTool ? 'tool' : role === 'user' ? 'user' : 'model',
      title,
      role,
      timestamp: e.timestamp,
      status: e.kind === 'import_error' ? 'failed' : linkedRequest?.status || 'unobserved',
      model: linkedRequest?.model || null,
      text,
      requestId: linkedRequest?.id || null,
      linkedRequest,
      raw: e,
    };
  });
}

function waterfallBarSvg(step, minTs, spanMs) {
  const svg = svgEl('svg', {
    viewBox: '0 0 1000 18',
    preserveAspectRatio: 'none',
    class: 'waterfall-svg',
  });
  svg.append(svgEl('rect', { x: 0, y: 5, width: 1000, height: 8, rx: 4, class: 'svg-track-bg' }));
  const pos = spanMs > 0 ? Math.min(960, Math.max(0, Math.round(((step.timestamp - minTs) / spanMs) * 960))) : 0;
  const barCls = step.status === 'failed' ? 'svg-err-bar' : step.kind === 'tool' ? 'svg-output-bar' : 'svg-wait-bar';
  svg.append(svgEl('rect', { x: pos, y: 2, width: 28, height: 14, rx: 4, class: barCls }));
  return svg;
}

function renderSessionWorkspace() {
  const listData = state.sessionListData || { total: 0, items: [] };
  const shell = el('div', 'session-shell');

  // Left Pane: Session List
  const sidebar = el('aside', 'session-sidebar');
  const head = el('div', 'session-sidebar-head');
  const titleRow = add(
    el('div', 'session-sidebar-title'),
    el('h2', '', `会话 · ${num(listData.total)}`),
    btn('立即导入', 'btn btn-sm', async () => {
      try {
        await api('/api/import', { method: 'POST', body: '{}' });
        toast('已完成本机原生会话增量导入');
        await refresh();
      } catch (err) {
        showError(err);
      }
    }),
  );

  const searchRow = el('div', 'session-search-row');
  const searchInput = el('input');
  searchInput.id = 'session-search';
  searchInput.type = 'text';
  searchInput.placeholder = '搜索标题或 ID（/ 聚焦）';
  searchInput.value = state.sessionSearch;
  searchInput.setAttribute('aria-label', '搜索会话');
  let searchTimer = null;
  searchInput.addEventListener('input', () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(() => {
      state.sessionSearch = searchInput.value;
      state.sessionOffset = 0;
      refresh();
    }, 320);
  });

  const harnessSelect = el('select');
  harnessSelect.setAttribute('aria-label', '筛选客户端');
  for (const [val, label] of [
    ['', '全部'],
    ['pi', 'pi'],
    ['opencode2', 'opencode2'],
    ['claude-code', 'Claude Code'],
  ]) {
    harnessSelect.add(new Option(label, val));
  }
  harnessSelect.value = state.sessionHarness;
  harnessSelect.addEventListener('change', () => {
    state.sessionHarness = harnessSelect.value;
    state.sessionOffset = 0;
    refresh();
  });

  add(searchRow, searchInput, harnessSelect);
  add(head, titleRow, searchRow);
  add(sidebar, head);

  const listWrap = el('div', 'session-list');
  if (!listData.items.length) {
    add(listWrap, el('div', 'empty', '暂无匹配的本机会话。后台每 15 秒只读检查 pi / OpenCode / Claude Code 轨迹。'));
  } else {
    for (const s of listData.items) {
      const selected = s.id === state.selectedSessionId;
      const item = el('button', `session-card ${selected ? 'selected' : ''}`);
      item.type = 'button';
      const cov =
        s.coverage === 'native'
          ? pill('原生轨迹', '')
          : s.coverage === 'partial'
            ? pill('含解析异常', 'warn')
            : pill('仅网关请求', 'neutral');
      add(
        item,
        add(
          el('div', 'session-card-top'),
          el('span', 'session-card-title', s.title || s.native_id),
          el('span', 'session-card-time', timeOnly(s.updated)),
        ),
        add(
          el('div', 'session-card-sub'),
          el('span', '', HARNESS_LABELS[s.harness] || s.harness),
          el('span', '', `${num(s.events)} 事件`),
          el('span', '', `${num(s.requests)} 请求`),
          cov,
        ),
      );
      item.addEventListener('click', () => {
        state.selectedSessionId = s.id;
        refresh();
      });
      add(listWrap, item);
    }
  }
  add(
    sidebar,
    listWrap,
    listData.total > 50
      ? paginationEl(state.sessionOffset, listData.total, 50, (next) => {
          state.sessionOffset = next;
          refresh();
        })
      : null,
  );
  add(shell, sidebar);

  // Center & Right Panes
  const detail = state.sessionDetailData;
  if (!detail) {
    add(
      shell,
      add(el('section', 'session-canvas'), el('div', 'empty', '请在左侧选择一个会话以回放对话与时间轴')),
      add(el('aside', 'session-inspector'), el('div', 'empty', '选择任意步骤查看详情')),
    );
    return shell;
  }

  const s = detail.session;
  const steps = state.sessionSteps;
  const currentIdx = Math.min(
    Math.max(0, (state.sessionStepSelection[s.id] ?? 0) - detail.offset),
    Math.max(0, steps.length - 1),
  );
  const activeStep = steps[currentIdx] || null;

  const canvas = el('section', 'session-canvas');
  const cHead = add(
    el('div', 'session-canvas-head'),
    add(
      el('div'),
      el('strong', '', s.title || s.native_id),
      el('div', 'small-note', `${HARNESS_LABELS[s.harness] || s.harness} · ${s.native_id}${s.cwd ? ' · ' + s.cwd : ''}`),
    ),
    add(
      el('div', 'vendor-meta'),
      pill(`${detail.total_events || steps.length} 步骤`, 'neutral'),
      pill(`${detail.requests.length} 个网关请求`, ''),
    ),
  );

  const tabs = el('div', 'session-canvas-tabs');
  tabs.setAttribute('role', 'tablist');
  for (const [id, label] of [
    ['conversation', '对话回放'],
    ['timeline', '时间轴瀑布'],
  ]) {
    const tBtn = btn(label, `tab-btn ${state.sessionView === id ? 'active' : ''}`, () => {
      state.sessionView = id;
      refreshSessionViewOnly();
    });
    tBtn.setAttribute('role', 'tab');
    tBtn.setAttribute('aria-selected', String(state.sessionView === id));
    add(tabs, tBtn);
  }

  const scroll = el('div', 'session-scroll');
  if (!steps.length) {
    add(scroll, el('div', 'empty', '该会话暂无可展示的事件或请求。'));
  } else if (state.sessionView === 'conversation') {
    for (let i = 0; i < steps.length; i++) {
      const st = steps[i];
      const isSelected = i === currentIdx;
      const card = el(
        'button',
        `step-card ${isSelected ? 'selected' : ''} ${st.status === 'failed' ? 'is-error' : ''}`,
      );
      card.type = 'button';
      card.setAttribute('aria-pressed', String(isSelected));
      card.dataset.stepIndex = String(i);
      const sHead = add(
        el('div', 'step-head'),
        el('span', 'step-num', st.index),
        el('strong', '', st.title),
        st.model ? pill(st.model, 'neutral') : null,
        st.kind === 'tool' ? pill('耗时未采集 —', 'neutral') : null,
        el('span', 'small-note', timeOnly(st.timestamp)),
      );
      if (st.linkedRequest) {
        add(
          sHead,
          pill(
            `输入 ${num(st.linkedRequest.input)} / 输出 ${num(st.linkedRequest.output)}`,
            '',
          ),
        );
      }
      const body = el('div', 'step-body-text', st.text || '（无正文内容，见右侧原始事件）');
      add(card, sHead, body);
      card.addEventListener('click', () => {
        state.sessionStepSelection[s.id] = detail.offset + i;
        refreshSessionViewOnly();
      });
      add(scroll, card);
    }
  } else {
    const minTs = Math.min(...steps.map((x) => x.timestamp || 0));
    const maxTs = Math.max(...steps.map((x) => x.timestamp || 0));
    const spanMs = Math.max(1, maxTs - minTs);
    const wf = el('div', 'waterfall-list');
    for (let i = 0; i < steps.length; i++) {
      const st = steps[i];
      const item = el('button', `waterfall-item ${i === currentIdx ? 'selected' : ''}`);
      item.type = 'button';
      item.setAttribute('aria-pressed', String(i === currentIdx));
      item.dataset.stepIndex = String(i);
      item.addEventListener('click', () => {
        state.sessionStepSelection[s.id] = detail.offset + i;
        refreshSessionViewOnly();
      });
      add(
        item,
        el('div', 'small-note', `#${st.index} ${st.title}`),
        waterfallBarSvg(st, minTs, spanMs),
        el('span', 'small-note mono', `+${ms(st.timestamp - minTs)}`),
      );
      add(wf, item);
    }
    add(
      scroll,
      el('p', 'small-note', '按本机记录时间戳绘制事件先后顺序；未采集起止时间的工具事件不伪造耗时。'),
      wf,
    );
  }
  if (!steps.length) scroll.append(el('div', 'empty', '此会话尚无可回放的事件'));
  add(canvas, cHead, tabs, scroll);
  if (detail.total_events > EVENTS_PER_PAGE) {
    const pages = paginationEl(detail.offset, detail.total_events, EVENTS_PER_PAGE, (next) => {
      state.sessionStepSelection[s.id] = next;
      refresh();
    });
    pages.setAttribute('aria-label', '会话事件分页');
    canvas.append(pages);
  }
  add(shell, canvas);

  // Right Pane: Step Inspector
  const inspector = el('aside', 'session-inspector');
  if (!activeStep) {
    add(inspector, el('div', 'empty', '暂无可检视步骤'));
  } else {
    const iHead = add(
      el('div', 'inspector-head'),
      el('h3', '', `步骤 ${activeStep.index} · ${activeStep.title}`),
      add(
        el('div', 'provider-actions'),
        btn('←', 'btn btn-sm', () => {
          if (currentIdx > 0) {
            state.sessionStepSelection[s.id] = detail.offset + currentIdx - 1;
            refreshSessionViewOnly();
          }
        }),
        btn('→', 'btn btn-sm', () => {
          if (currentIdx < steps.length - 1) {
            state.sessionStepSelection[s.id] = detail.offset + currentIdx + 1;
            refreshSessionViewOnly();
          }
        }),
      ),
    );
    const iTabs = el('div', 'inspector-tabs');
    for (const [id, label] of [
      ['request', '详情与关联'],
      ['output', '文本内容'],
      ['raw', '原始事件'],
    ]) {
      add(
        iTabs,
        btn(label, `tab-btn ${state.inspectorTab === id ? 'active' : ''}`, () => {
          state.inspectorTab = id;
          refreshSessionViewOnly();
        }),
      );
    }
    const iBody = el('div', 'inspector-body');
    if (state.inspectorTab === 'request') {
      const kv = el('dl', 'kv-list');
      add(kv, el('dt', '', '时间'), el('dd', 'mono', dateStr(activeStep.timestamp)));
      add(kv, el('dt', '', '角色 / 类型'), el('dd', '', activeStep.role));
      add(kv, el('dt', '', '状态'), add(el('dd'), statusPill(activeStep.status)));
      if (activeStep.linkedRequest) {
        const lr = activeStep.linkedRequest;
        add(kv, el('dt', '', '模型'), el('dd', 'mono', lr.model || '—'));
        add(kv, el('dt', '', '输入 / 输出'), el('dd', 'mono', `${num(lr.input)} / ${num(lr.output)}`));
        add(kv, el('dt', '', '缓存读 / 写'), el('dd', 'mono', `${num(lr.cache_read)} / ${num(lr.cache_write)}`));
      }
      add(iBody, kv);
      if (activeStep.requestId) {
        add(
          iBody,
          btn('查看完整网关请求详情 →', 'btn btn-primary btn-sm', () =>
            openRequestDetail(activeStep.requestId),
          ),
        );
      }
      add(iBody, el('pre', 'code-block', activeStep.text || '—'));
    } else if (state.inspectorTab === 'output') {
      add(
        iBody,
        btn('复制内容', 'btn btn-sm', () => copyText(activeStep.text || '')),
        el('pre', 'code-block', activeStep.text || '（无文本输出）'),
      );
    } else {
      const rawJson = JSON.stringify(activeStep.raw, null, 2);
      add(
        iBody,
        btn('复制原始 JSON', 'btn btn-sm', () => copyText(rawJson)),
        el('pre', 'code-block', rawJson),
      );
    }
    add(inspector, iHead, iTabs, iBody);
  }
  add(shell, inspector);
  return shell;
}

function refreshSessionViewOnly() {
  if (state.page !== 'sessions') return;
  const positions = ['.session-list', '.session-scroll', '.inspector-body']
    .map((selector) => [selector, $(selector)?.scrollTop || 0]);
  const focus = document.activeElement;
  const step = focus?.dataset.stepIndex;
  const label = focus?.textContent;
  const tab = focus?.classList.contains('tab-btn');
  $('#content').replaceChildren(renderSessionWorkspace());
  for (const [selector, top] of positions) $(selector)?.scrollTo(0, top);
  if (step != null) $(`[data-step-index="${step}"]`)?.focus({ preventScroll: true });
  if (tab) [...document.querySelectorAll('.tab-btn')].find((b) => b.textContent === label)?.focus({ preventScroll: true });
}

async function renderSessions() {
  const generation = state.generation;
  const list = await api(
    '/api/sessions?' +
      qs({
        harness: state.sessionHarness,
        q: state.sessionSearch,
        offset: state.sessionOffset,
      }),
  );
  if (generation !== state.generation) return;
  const selected = list.items.find((s) => s.id === state.selectedSessionId) || list.items[0];
  const lastStep = selected ? Math.min(state.sessionStepSelection[selected.id] ?? 0, Math.max(0, selected.events - 1)) : 0;
  const offset = Math.floor(lastStep / EVENTS_PER_PAGE) * EVENTS_PER_PAGE;
  const detail = selected ? await api('/api/sessions/' + encodeURIComponent(selected.id) + '?offset=' + offset) : null;
  if (generation !== state.generation) return;
  state.sessionListData = list;
  state.selectedSessionId = selected?.id || null;
  state.sessionDetailData = detail;
  state.sessionSteps = detail ? buildSessionSteps(detail) : [];
  return renderSessionWorkspace();
}

/* ==================== 7. 采集与保留设置 Settings ==================== */

async function renderSettings() {
  const v = await api('/api/settings');
  showStorage(v);
  const panel = el('section', 'panel settings-card');
  const bodyCb = el('input');
  bodyCb.type = 'checkbox';
  bodyCb.setAttribute('aria-label', '保存完整请求 / 响应正文');
  bodyCb.checked = v.capture_bodies;
  const nativeCb = el('input');
  nativeCb.type = 'checkbox';
  nativeCb.setAttribute('aria-label', '自动导入客户端原生会话');
  nativeCb.checked = v.import_sessions;
  const daysInput = el('input');
  daysInput.type = 'number';
  daysInput.required = true;
  daysInput.min = '1';
  daysInput.max = '3650';
  daysInput.value = v.retention_days;
  daysInput.setAttribute('aria-label', '保留天数');

  const saveBtn = btn('保存设置', 'btn btn-primary', async () => {
    if (!daysInput.reportValidity()) return;
    try {
      await api('/api/settings', {
        method: 'POST',
        body: JSON.stringify({
          capture_bodies: bodyCb.checked,
          import_sessions: nativeCb.checked,
          retention_days: Number(daysInput.value),
        }),
      });
      toast('采集与保留设置已保存');
      await refresh();
    } catch (err) {
      showError(err);
    }
  });

  const pruneBtn = btn('按保留策略立即清理', 'btn btn-danger', async () => {
    if (!confirm('仅清理已到期的本机观测副本，不删除客户端原生会话文件，继续？')) return;
    try {
      const res = await api('/api/prune', { method: 'POST', body: '{}' });
      toast(`已清理 ${num(res.removed_requests)} 条过期请求记录`);
      refresh();
    } catch (err) {
      showError(err);
    }
  });

  add(
    panel,
    el('h2', '', '本机观测采集与数据保留'),
    add(
      el('div', 'setting-row'),
      add(
        el('div'),
        el('strong', '', '保存完整请求 / 响应正文'),
        el('p', 'small-note', '仅存于本机 0600 SQLite 数据库，落盘前自动脱敏所有已知密钥。关闭后只记录耗时与 Token 指标。'),
      ),
      bodyCb,
    ),
    add(
      el('div', 'setting-row'),
      add(
        el('div'),
        el('strong', '', '自动导入客户端原生会话'),
        el('p', 'small-note', '后台每 15 秒只读检查 pi、OpenCode V2、Claude Code 的本机轨迹。'),
      ),
      nativeCb,
    ),
    add(
      el('div', 'setting-row'),
      add(
        el('div'),
        el('strong', '', '本机保留天数（1–3650）'),
        el('p', 'small-note', '到期仅清理本机观测副本，绝不修改或删除客户端原会话文件。'),
      ),
      daysInput,
    ),
    add(
      el('div', 'setting-row'),
      el(
        'p',
        'small-note',
        `数据库体积 ${(v.database_bytes / 1048576).toFixed(2)} MB · 最近导入 ${dateStr(v.last_import?.checked_at)} · 失败来源 ${v.last_import?.failed_sources ?? 0}`,
      ),
      add(el('div', 'provider-actions'), pruneBtn, saveBtn),
    ),
    el(
      'p',
      'small-note',
      '历史原生会话中的非网关请求不会冒充实测网关调用；未知 Token、缓存与计费金额严格显示为 —。',
    ),
  );
  return panel;
}

/* ==================== Router & Boot ==================== */

async function refresh() {
  if (!state.authenticated && $('#login').hidden === false) return;
  const generation = ++state.generation;
  clearError();

  const showTopFilters = state.page === 'overview' || state.page === 'requests';
  $('#filters').hidden = !showTopFilters;

  try {
    if (state.page === 'requests' && !state.groups.length) {
      const ov = await api('/api/overview?' + qs(filters()));
      syncFilterOptions(ov.groups);
    }
    const handlers = {
      onboarding: renderOnboarding,
      providers: renderProviders,
      integrations: renderIntegrations,
      overview: () => renderOverview(filters()),
      requests: () => renderRequests(filters()),
      sessions: renderSessions,
      settings: renderSettings,
    };
    const node = await (handlers[state.page] || renderOnboarding)();
    if (generation !== state.generation) return;

    const content = $('#content');
    const search = document.activeElement?.id === 'session-search' ? document.activeElement : null;
    content.className = state.page === 'sessions' ? 'stage-content sessions-mode' : 'stage-content';
    content.replaceChildren(node);
    if (search && state.page === 'sessions') {
      $('#session-search').focus({ preventScroll: true });
      $('#session-search').setSelectionRange(search.selectionStart, search.selectionEnd);
    }
    $('#refresh').title = '刷新本机数据 · 更新于 ' + timeOnly(Date.now());
  } catch (err) {
    if (generation === state.generation) {
      showError(err);
    }
  }
}

function navigate(page, replace = false) {
  if (!state.authenticated) return;
  if (page !== state.page) {
    $('#content').replaceChildren();
    window.scrollTo(0, 0);
  }
  state.page = Object.hasOwn(PAGE_TITLES, page) ? page : 'onboarding';
  state.offset = 0;
  $('#title').textContent = PAGE_TITLES[state.page];
  document.title = PAGE_TITLES[state.page] + ' · Loom';
  $('#page-select').value = state.page;
  document.querySelectorAll('.nav-item').forEach((a) => {
    const active = a.hash === '#' + state.page;
    a.classList.toggle('active', active);
    if (active) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  });
  if (location.hash !== '#' + state.page) {
    if (replace) history.replaceState(null, '', '#' + state.page);
    else history.pushState(null, '', '#' + state.page);
  }
  refresh();
}

function parseHashTarget() {
  const raw = location.hash.slice(1);
  if (!raw) return { ticket: null, page: null };
  if (raw.includes('=')) {
    const params = new URLSearchParams(raw);
    return { ticket: params.get('ticket'), page: params.get('page') };
  }
  return { ticket: null, page: Object.hasOwn(PAGE_TITLES, raw) ? raw : null };
}

document.querySelectorAll('.nav-item').forEach((a) => {
  $('#page-select').add(new Option(a.textContent, a.hash.slice(1)));
});
$('#page-select').addEventListener('change', (event) => navigate(event.target.value));
$('#runtime-console').textContent = 'Web Dashboard: ' + location.host;

$('#refresh').addEventListener('click', async () => {
  try {
    if (!['onboarding', 'providers', 'integrations'].includes(state.page)) await loadSetup();
    if (state.page !== 'settings') showStorage(await api('/api/settings'));
    await refresh();
  } catch (err) {
    showError(err);
  }
});
$('#close-detail').addEventListener('click', () => $('#detail').close());
$('#close-provider-dialog').addEventListener('click', () => $('#provider-dialog').close());
$('#cancel-provider-dialog').addEventListener('click', () => $('#provider-dialog').close());
$('#provider-dialog').addEventListener('close', () => { $('#cf-key').value = ''; });
$('#copy-console-cmd').addEventListener('click', () => copyText('loom console', '已复制登录命令'));

$('#quick-sync').addEventListener('click', async () => {
  try {
    await api('/api/sync', { method: 'POST', body: '{}' });
    toast('已完成本机客户端同步');
    if (['onboarding', 'providers', 'integrations'].includes(state.page)) {
      refresh();
    }
  } catch (err) {
    showError(err);
  }
});

$('#custom-provider-form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  const errBox = $('#cf-error');
  errBox.hidden = true;
  const submitBtn = $('#cf-submit');
  submitBtn.disabled = true;
  try {
    const payload = {
      provider_id: $('#cf-provider-id').value.trim() || undefined,
      prefix: $('#cf-prefix').value.trim(),
      name: $('#cf-name').value.trim(),
      base_url: $('#cf-base-url').value.trim(),
      anthropic_base_url: $('#cf-anthropic-url').value.trim(),
      billing: $('#cf-billing').value.trim(),
      models_text: $('#cf-models').value.trim(),
      reasoning: $('#cf-reasoning').checked,
      api_key: $('#cf-key').value.trim(),
    };
    const saved = await api('/api/providers/custom', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
    $('#provider-dialog').close();
    toast(saved.sync_warning || '自定义厂商已保存并同步客户端');
    navigate('providers');
  } catch (err) {
    errBox.textContent = err.message || '保存失败';
    errBox.hidden = false;
  } finally {
    submitBtn.disabled = false;
  }
});

for (const button of document.querySelectorAll('[data-range]')) {
  button.addEventListener('click', () => {
    state.rangeHours = Number(button.dataset.range);
    document.querySelectorAll('[data-range]').forEach((other) => {
      other.classList.toggle('active', other === button);
      other.setAttribute('aria-pressed', String(other === button));
    });
    state.offset = 0;
    refresh();
  });
}

for (const id of ['provider', 'model', 'harness']) {
  $('#' + id).addEventListener('change', () => {
    state.offset = 0;
    refresh();
  });
}

window.addEventListener('hashchange', () => {
  const target = parseHashTarget();
  if (target.ticket) {
    openWorkspace(target);
  } else if (target.page && target.page !== state.page) {
    navigate(target.page);
  }
});

window.addEventListener('keydown', (e) => {
  if (document.querySelector('dialog[open]') || e.target?.matches('input,textarea,select')) return;
  if (state.page === 'sessions' && e.key === '/') {
    e.preventDefault();
    $('#session-search')?.focus();
  }
  if (state.page === 'sessions' && e.altKey && (e.key === 'ArrowDown' || e.key === 'ArrowUp')) {
    const detail = state.sessionDetailData;
    const steps = state.sessionSteps;
    if (!detail || !steps.length) return;
    e.preventDefault();
    const cur = state.sessionStepSelection[detail.session.id] ?? 0;
    const next = e.key === 'ArrowDown' ? cur + 1 : cur - 1;
    if (next >= detail.offset && next < detail.offset + steps.length) {
      state.sessionStepSelection[detail.session.id] = next;
      refreshSessionViewOnly();
      $(`[data-step-index="${next - detail.offset}"]`)?.focus();
    }
  }
});

async function openWorkspace({ ticket, page }) {
  if (ticket) {
    history.replaceState(null, '', location.pathname);
    try {
      await api('/api/login', {
        method: 'POST',
        body: JSON.stringify({ ticket }),
      });
    } catch (err) {
      showError(err);
      return;
    }
  }
  try {
    const setup = await loadSetup();
    const target = Object.hasOwn(PAGE_TITLES, page) ? page : setup.needs_setup ? 'onboarding' : 'overview';
    navigate(target, true);
    if (target !== 'settings') showStorage(await api('/api/settings'));
  } catch (err) {
    if ($('#login').hidden) showError(err);
  }
}

openWorkspace(parseHashTarget());

setInterval(() => {
  if (
    state.authenticated &&
    !document.hidden &&
    !$('#detail').open &&
    !$('#provider-dialog').open &&
    ['overview', 'requests'].includes(state.page) &&
    !document.activeElement?.matches('input,select,textarea')
  ) {
    refresh();
  }
}, 15000);
