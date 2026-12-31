const $ = (selector) => document.querySelector(selector);
const names = { codex: 'Codex', cursor: 'Cursor', copilot: 'GitHub Copilot' };
const state = { token: '', platform: 'codex', accounts: [], activeAccountId: null, busy: false, service: null, refreshing: false, session: 0 };
let codexLogin = null;
let loginPolling = false;
const maxBytes = 1024 * 1024;

function status(message, isError = false) {
  const element = $('#status');
  element.textContent = message;
  element.classList.toggle('error', isError);
  element.hidden = !message;
}

function showCodexCommand(command = '', account = '') {
  $('#codex-command').value = command;
  $('#codex-launch-help').textContent = command ? `Run this command on the Cockpit server to open the Codex instance for ${account}.` : '';
  $('#codex-launch').hidden = !command;
}

function clearCodexLogin() {
  codexLogin = null;
  $('#codex-device-code').value = '';
  $('#codex-sign-in-details').hidden = true;
  $('#codex-sign-in').hidden = false;
}

function disconnect() {
  if (codexLogin && state.token) {
    void request('accounts/codex/login/cancel', JSON.stringify({ login_id: codexLogin })).catch(() => {});
  }
  clearCodexLogin();
  state.session += 1;
  state.token = '';
  state.service = null;
  state.refreshing = false;
  $('#service-key').value = '';
  $('#service-details').hidden = true;
  $('#service-accounts').replaceChildren();
  $('#refresh-panel').hidden = true;
  $('#refresh-results').replaceChildren();
  state.accounts = [];
  state.activeAccountId = null;
  showCodexCommand();
  $('#accounts').replaceChildren();
  $('#bin-accounts').replaceChildren();
  $('#workspace').hidden = true;
  $('#disconnect').hidden = true;
  $('#login').hidden = false;
  $('#token').value = '';
  $('#import-json').value = '';
  $('#import-file').value = '';
  $('#token').focus();
}

async function request(path, body, timeoutMs = 180_000) {
  const response = await fetch(`./api/${path}`, {
    method: body === undefined ? 'GET' : 'POST',
    headers: { Authorization: `Bearer ${state.token}`, ...(body === undefined ? {} : { 'Content-Type': 'application/json' }) },
    body,
    cache: 'no-store',
    // Authenticated reverse proxies such as code-server require their session cookie.
    credentials: 'same-origin',
    signal: AbortSignal.timeout(timeoutMs),
  });
  const data = await response.json();
  if (response.status === 401) disconnect();
  if (!response.ok) throw new Error(data.error || `Request failed (${response.status})`);
  return data;
}

function api(path, body, timeoutMs) {
  return request(`accounts/${state.platform}${path}`, body, timeoutMs);
}

function updateControls() {
  if (state.busy) return;
  $('#refresh-all').disabled = state.refreshing;
  if (state.service) {
    $('#service-start').disabled = state.service.running || !state.service.member_count;
    $('#service-stop').disabled = !state.service.running && !state.service.enabled;
    for (const id of ['service-scope', 'service-port', 'service-save']) $(`#${id}`).disabled = state.service.running;
  }
}

async function loadService() {
  const session = state.session;
  const service = await request('api-service');
  if (!state.token || state.session !== session) return;
  const previous = state.service;
  state.service = service;
  if (!previous || previous.access_scope !== service.access_scope || previous.port !== service.port) {
    $('#service-scope').value = service.access_scope;
    $('#service-port').value = service.port;
  }
  $('#service-network-hint').textContent = service.access_scope === 'lan'
    ? 'LAN enabled: use this server’s LAN IP in place of 127.0.0.1 in the Base URL, and allow the API port through its firewall. Stop the service to change settings.'
    : 'Local access only. Stop the service to change settings. Port 0 assigns an available port on next start.';
  $('#service-status').textContent = service.running ? 'Running' : service.error ? 'Error' : 'Stopped';
  $('#service-endpoint').textContent = service.port ? `Base URL: ${service.base_url} · ${service.member_count} pool members` : `Port assigned on first start · ${service.member_count} pool members`;
  $('#service-error').textContent = service.error || '';
  $('#service-error').hidden = !service.error;
  const list = $('#service-accounts');
  list.replaceChildren();
  if (!service.accounts.length) {
    const empty = document.createElement('p');
    empty.textContent = 'Import saved Codex accounts below, then add them to the service pool.';
    list.append(empty);
  }
  for (const account of service.accounts) {
    const row = document.createElement('div');
    row.className = 'service-member';
    const info = document.createElement('div');
    const name = document.createElement('span');
    name.textContent = account.email;
    const detail = document.createElement('small');
    detail.textContent = [account.member ? 'In pool' : 'Saved account', account.reason].filter(Boolean).join(' · ');
    info.append(name, detail);
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = account.member ? 'Remove from pool' : 'Add to pool';
    button.disabled = state.busy || (!account.member && !account.eligible);
    if (!account.member && !account.eligible) button.dataset.ineligible = 'true';
    button.addEventListener('click', () => void run(async () => {
      const result = await request(`api-service/accounts/${account.member ? 'remove' : 'add'}`, JSON.stringify({ account_ids: [account.id] }));
      await loadService();
      const skipped = result.skipped_accounts || [];
      status(skipped.length ? skipped.map(a => a.reason).join('; ') : account.member ? 'Removed from pool. Saved account retained.' : 'Added to service pool.', skipped.length > 0);
    }));
    row.append(info, button);
    list.append(row);
  }
  updateControls();
}

function renderRefresh(job) {
  state.refreshing = job.running;
  $('#refresh-panel').hidden = false;
  const failures = job.results.filter(result => !result.success);
  $('#refresh-progress').textContent = `${job.running ? 'Refreshing' : 'Finished'} · ${job.completed}/${job.total} accounts · ${failures.length} failed`;
  $('#refresh-meter').max = Math.max(job.total, 1);
  $('#refresh-meter').value = job.completed;
  const list = $('#refresh-results');
  list.replaceChildren();
  for (const result of job.results) {
    const item = document.createElement('li');
    item.textContent = `${names[result.platform] || result.platform} · ${result.account_id || 'Account list'}: ${result.success ? (result.note || 'Updated') : result.error}`;
    list.append(item);
  }
  updateControls();
}

async function loadRefresh() {
  const session = state.session;
  const job = await request('accounts/refresh-all');
  if (!state.token || state.session !== session) return;
  const wasRunning = state.refreshing;
  if (job.running || job.total || job.results.length || wasRunning) renderRefresh(job);
  if (wasRunning && !job.running && !state.busy) {
    await load();
    status('All account status refresh finished. See results above.');
  }
}

async function run(operation) {
  if (state.busy) return;
  state.busy = true;
  document.body.setAttribute('aria-busy', 'true');
  for (const control of document.querySelectorAll('button, input, textarea, select')) control.disabled = true;
  status('Working…');
  try {
    await operation();
  } catch (error) {
    status(error instanceof Error ? error.message : String(error), true);
  } finally {
    state.busy = false;
    document.body.removeAttribute('aria-busy');
    for (const control of document.querySelectorAll('button, input, textarea, select')) control.disabled = false;
    for (const button of document.querySelectorAll('#service-accounts button[data-ineligible]')) button.disabled = true;
    updateControls();
  }
}

function render() {
  $('#restart-codex').hidden = state.platform !== 'codex';
  $('#codex-add').hidden = state.platform !== 'codex';
  const query = $('#search').value.trim().toLowerCase();
  const visible = state.accounts.filter((a) => `${a.email} ${a.id} ${a.tags.join(' ')}`.toLowerCase().includes(query));
  $('#count').textContent = String(state.accounts.length);
  const list = $('#accounts');
  list.replaceChildren();
  if (!visible.length) {
    const empty = document.createElement('p');
    empty.className = 'empty';
    empty.textContent = query ? 'No accounts match your search.' : `No ${names[state.platform]} accounts yet. ${state.platform === 'codex' ? 'Add or import' : 'Import'} an account to get started.`;
    list.append(empty);
  }
  for (const account of visible) {
    const row = $('#account-template').content.cloneNode(true);
    const active = account.id === state.activeAccountId;
    row.querySelector('h3').textContent = account.email;
    row.querySelector('.account-id').textContent = account.id;
    row.querySelector('.plan').textContent = account.plan || 'Account';
    row.querySelector('.active-account').hidden = !active;
    row.querySelector('.tags').textContent = account.tags.join(' · ');
    for (const quota of account.quotas) {
      const metric = document.createElement('div');
      const label = document.createElement('span');
      const meter = document.createElement('meter');
      const remaining = Math.round(quota.remaining_percent);
      label.textContent = `${quota.label} · ${remaining}% remaining`;
      meter.min = 0;
      meter.max = 100;
      meter.value = remaining;
      meter.setAttribute('aria-label', label.textContent);
      metric.append(label, meter);
      row.querySelector('.quotas').append(metric);
    }
    row.querySelector('.updated').textContent = account.updated_at
      ? `Updated ${new Date(account.updated_at * 1000).toLocaleString()}`
      : 'Quota has not been refreshed';
    const cliButton = row.querySelector('[data-action="cli-command"]');
    if (state.platform === 'codex') {
      cliButton.hidden = false;
      cliButton.addEventListener('click', () => void run(async () => {
        showCodexCommand();
        const result = await api(`/${encodeURIComponent(account.id)}/cli-command`, '{}');
        showCodexCommand(result.launch_command, account.email);
        $('#codex-launch').scrollIntoView({ block: 'nearest' });
        status('Codex instance is ready.');
      }));
    }
    for (const button of row.querySelectorAll('[data-action="refresh"], [data-action="switch"]')) {
      const action = button.dataset.action;
      const switching = action === 'switch';
      if (switching && (active || state.platform === 'copilot')) {
        button.hidden = true;
        continue;
      }
      button.addEventListener('click', () => {
        if (switching && !window.confirm(`Switch the default ${names[state.platform]} profile on the server to ${account.email}?`)) return;
        void run(async () => {
          await api(`/${encodeURIComponent(account.id)}/${action}`, '{}');
          try {
            await load();
          } catch (error) {
            if (!switching) throw error;
            state.activeAccountId = null;
            render();
            status(state.token
              ? 'Default account updated on the server. Reload the list to verify the active account.'
              : 'Default account updated on the server. Reconnect to verify the active account.');
            return;
          }
          status(switching ? 'Default account updated on the server.' : 'Quota refreshed.');
        });
      });
    }
    row.querySelector('[data-action="bin"]').addEventListener('click', () => {
      if (state.busy || !window.confirm(`Move ${account.email} to the bin? You can restore it from Bin. The server's client login will stay in place.`)) return;
      void run(async () => {
        await api(`/${encodeURIComponent(account.id)}/bin`, '{}');
        // Remove the card immediately even if a subsequent status reload fails.
        state.accounts = state.accounts.filter(a => a.id !== account.id);
        showCodexCommand();
        render();
        await load();
        await loadService();
        status('Account moved to bin. You can restore it from Bin.');
      });
    });
    list.append(row);
  }
}

async function loadBin() {
  const data = await api('/bin');
  const list = $('#bin-accounts');
  list.replaceChildren();
  if (!data.accounts.length) {
    const empty = document.createElement('p');
    empty.textContent = 'Bin is empty.';
    list.append(empty);
  }
  for (const account of data.accounts) {
    const row = document.createElement('div');
    row.className = 'service-member';
    const label = document.createElement('span');
    label.textContent = `${account.email} · ${new Date(account.deleted_at * 1000).toLocaleString()}`;
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = 'Restore';
    button.disabled = state.busy;
    button.addEventListener('click', () => void run(async () => {
      await api(`/bin/${encodeURIComponent(account.id)}/restore`, '{}');
      await load();
      await loadService();
      status('Account restored.');
    }));
    row.append(label, button);
    list.append(row);
  }
}

async function load() {
  const data = await api('');
  state.accounts = data.accounts;
  state.activeAccountId = data.active_account_id;
  showCodexCommand();
  $('#warning').textContent = data.warning || '';
  $('#warning').hidden = !data.warning;
  render();
  await loadBin();
}

$('#codex-sign-in').addEventListener('click', () => void run(async () => {
  const session = state.session;
  const result = await request('accounts/codex/login/start', '{}');
  if (!state.token || session !== state.session) return;
  codexLogin = result.loginId;
  $('#codex-device-code').value = result.userCode;
  $('#codex-sign-in').hidden = true;
  $('#codex-sign-in-details').hidden = false;
  $('#codex-sign-in-status').textContent = 'Waiting for authorization… Codes expire after 15 minutes.';
  status('Open Codex device sign-in and enter the one-time code.');
}));
$('#codex-sign-in-cancel').addEventListener('click', () => void run(async () => {
  await request('accounts/codex/login/cancel', JSON.stringify({ login_id: codexLogin }));
  clearCodexLogin();
  status('Codex sign-in cancelled.');
}));

async function pollCodexLogin() {
  if (!codexLogin || loginPolling || state.busy || !state.token) return;
  const login = codexLogin;
  const session = state.session;
  loginPolling = true;
  try {
    const result = await request('accounts/codex/login/poll', JSON.stringify({ login_id: login }));
    if (session !== state.session || login !== codexLogin) return;
    if (result.status === 'completed') {
      clearCodexLogin();
      if (state.platform === 'codex') await load();
      await loadService();
      status('Codex account added.');
    }
  } catch (error) {
    if (session !== state.session || login !== codexLogin) return;
    // Keep the code available after transport failures so polling can resume.
    if (error instanceof TypeError || error instanceof SyntaxError || error.name === 'TimeoutError') {
      $('#codex-sign-in-status').textContent = 'Connection interrupted. Retrying…';
    } else {
      clearCodexLogin();
      status(error.message, true);
    }
  } finally { loginPolling = false; }
}
setInterval(() => void pollCodexLogin(), 3000);

$('#connect-form').addEventListener('submit', (event) => {
  event.preventDefault();
  void run(async () => {
    state.token = $('#token').value.trim();
    await load();
    $('#token').value = '';
    $('#login').hidden = true;
    $('#workspace').hidden = false;
    $('#disconnect').hidden = false;
    await loadService();
    await loadRefresh();
    status('Connected to your server.');
  });
});

$('#disconnect').addEventListener('click', () => { disconnect(); status('Disconnected.'); });
$('#copy-command').addEventListener('click', async () => {
  const command = $('#codex-command');
  try {
    await navigator.clipboard.writeText(command.value);
    status('Command copied.');
  } catch {
    command.focus();
    command.select();
    status('Command selected. Use your keyboard shortcut to copy it.');
  }
});
$('#search').addEventListener('input', render);
$('#reload').addEventListener('click', () => void run(async () => { await load(); status('Account list updated.'); }));
$('#restart-codex').addEventListener('click', () => {
  if (state.busy || state.platform !== 'codex') return;
  if (!window.confirm('Restart the Codex background server for the default profile? Connected Codex sessions may need to reconnect.')) return;
  void run(async () => {
    status('Restarting Codex…');
    try {
      await api('/restart-daemon', '{}', 480_000);
    } catch (error) {
      if (error instanceof TypeError || error instanceof SyntaxError || error.name === 'TimeoutError') {
        throw new Error('Cockpit could not confirm the restart. Check the Codex daemon on the server before retrying.');
      }
      throw error;
    }
    status('Codex restarted. Reconnect any affected sessions.');
  });
});
for (const button of document.querySelectorAll('[data-platform]')) {
  button.addEventListener('click', () => void run(async () => {
    state.platform = button.dataset.platform;
    state.accounts = [];
    state.activeAccountId = null;
    showCodexCommand();
    $('#search').value = '';
    $('#import-json').value = '';
    $('#import-file').value = '';
    for (const tab of document.querySelectorAll('[data-platform]')) tab.setAttribute('aria-pressed', String(tab === button));
    render();
    $('#bin-accounts').replaceChildren();
    await load();
    status('');
  }));
}
$('#import-file').addEventListener('change', () => void run(async () => {
  const file = $('#import-file').files[0];
  if (!file) { status(''); return; }
  if (file.size > maxBytes) throw new Error('File exceeds the 1 MiB limit.');
  $('#import-json').value = await file.text();
  status('File ready to import.');
}));
$('#import-form').addEventListener('submit', (event) => {
  event.preventDefault();
  void run(async () => {
    const body = $('#import-json').value;
    if (new TextEncoder().encode(body).length > maxBytes) throw new Error('Import exceeds the 1 MiB limit.');
    JSON.parse(body);
    const result = await api('/import', body);
    $('#import-json').value = '';
    $('#import-file').value = '';
    await load();
    await loadService();
    status(`Imported ${result.imported} account${result.imported === 1 ? '' : 's'}.`);
  });
});

$('#service-config').addEventListener('submit', (event) => {
  event.preventDefault();
  const settings = { access_scope: $('#service-scope').value, port: Number($('#service-port').value) };
  void run(async () => {
    await request('api-service/config', JSON.stringify(settings));
    await loadService();
    status('API service settings saved. Start the service to apply them.');
  });
});
$('#service-reload').addEventListener('click', () => void run(async () => { await loadService(); status('Service status updated.'); }));
for (const action of ['start', 'stop']) {
  $(`#service-${action}`).addEventListener('click', () => void run(async () => {
    try {
      await request(`api-service/${action}`, '{}');
    } finally {
      await loadService();
    }
    status(action === 'start' ? 'API service started.' : 'API service stopped.');
  }));
}
$('#service-connection').addEventListener('click', () => void run(async () => {
  if (!$('#service-details').hidden) {
    $('#service-details').hidden = true;
    $('#service-key').value = '';
    return;
  }
  const details = await request('api-service/connection');
  $('#service-key').value = details.api_key;
  $('#service-details').hidden = false;
  status('Service connection details ready.');
}));
$('#service-copy').addEventListener('click', async () => {
  const key = $('#service-key');
  try { await navigator.clipboard.writeText(key.value); status('API key copied.'); }
  catch { key.focus(); key.select(); status('API key selected. Use your keyboard shortcut to copy it.'); }
});
$('#refresh-all').addEventListener('click', () => void run(async () => {
  const job = await request('accounts/refresh-all', '{}');
  renderRefresh(job);
  status(job.running ? 'Refreshing all saved accounts across Codex, Cursor, and GitHub Copilot.' : 'No saved accounts to refresh.');
}));

async function poll() {
  try {
    if (state.token && !state.busy && !document.hidden) {
      await loadService();
      await loadRefresh();
    }
  } catch (error) {
    if (state.token) {
      $('#service-status').textContent = 'Unknown';
      $('#service-error').textContent = error.message || 'Could not reload status. Retry when the server is available.';
      $('#service-error').hidden = false;
    }
  } finally { setTimeout(poll, 3000); }
}
setTimeout(poll, 3000);
