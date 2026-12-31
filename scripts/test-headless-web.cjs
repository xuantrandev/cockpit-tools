// Browser smoke test using Node 22's built-in CDP WebSocket support.
// Set HEADLESS_WEB_BROWSER to a Chromium executable; no npm packages are needed.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const http = require('node:http');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const { createInterface } = require('node:readline');

const root = path.resolve(__dirname, '..');
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'cockpit-headless-web-'));
const token = 'browser-smoke-test-only-token-1234567890';
const browserPath = process.env.HEADLESS_WEB_BROWSER || (process.platform === 'darwin'
  ? '/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge'
  : process.platform === 'win32'
    ? 'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe'
    : 'chromium');
const cliPath = process.env.COCKPIT_CLI_BINARY || path.join(root, 'target', 'debug', process.platform === 'win32' ? 'cockpit-cli.exe' : 'cockpit-cli');
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
let server, browser, socket, proxy;

async function waitFor(read, label) {
  for (let i = 0; i < 100; i++) {
    const result = await read();
    if (result) return result;
    await pause(100);
  }
  throw new Error(`Timed out waiting for ${label}`);
}

async function main() {
  let launchError;
  const codexHome = path.join(scratch, 'codex');
  const restartLog = path.join(codexHome, 'restart.log');
  const fixtureBin = path.join(scratch, 'bin');
  if (process.platform !== 'win32') {
    fs.mkdirSync(fixtureBin);
    fs.writeFileSync(path.join(fixtureBin, 'codex'), `#!/bin/sh
printf '%s\\n' "$@" >> "$CODEX_HOME/restart.log"
printf '%s\\n' '{"status":"restarted","pid":42}'
`, { mode: 0o755 });
  }
  server = spawn(cliPath, ['serve', '--port', '0'], {
    env: {
      ...process.env,
      PATH: [fixtureBin, process.env.PATH].filter(Boolean).join(path.delimiter),
      COCKPIT_WEB_TOKEN: token,
      COCKPIT_TOOLS_DATA_DIR: path.join(scratch, 'accounts'),
      CODEX_HOME: codexHome,
    },
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  server.on('error', error => { launchError = error; });
  let address;
  createInterface({ input: server.stderr }).on('line', line => {
    if (line.startsWith('Cockpit browser UI: ')) address = line.slice('Cockpit browser UI: '.length);
  });
  await waitFor(() => { if (launchError) throw launchError; return address; }, 'server address');
  const proxyRequests = [];
  if (process.env.HEADLESS_WEB_PROXY === '1') {
    const upstreamAddress = new URL(address);
    const prefix = '/proxy/1422/';
    proxy = http.createServer((request, response) => {
      proxyRequests.push({ method: request.method, url: request.url, cookie: request.headers.cookie });
      if (!request.url.startsWith(prefix)) {
        response.writeHead(404).end();
        return;
      }
      // Model code-server's authenticated proxy, including its cookie requirement.
      if (request.url !== prefix && request.headers.cookie !== 'proxy-session=browser-test') {
        response.writeHead(401).end('Proxy session required');
        return;
      }
      const upstream = http.request({
        hostname: upstreamAddress.hostname,
        port: upstreamAddress.port,
        method: request.method,
        path: '/' + request.url.slice(prefix.length),
        headers: request.headers,
      }, result => {
        const headers = { ...result.headers };
        if (request.url === prefix) {
          headers['set-cookie'] = 'proxy-session=browser-test; Path=/proxy/1422/; HttpOnly; SameSite=Strict';
        }
        response.writeHead(result.statusCode, headers);
        result.pipe(response);
      });
      upstream.on('error', error => { response.writeHead(502).end(error.message); });
      request.pipe(upstream);
    });
    proxy.listen(0, '127.0.0.1');
    await once(proxy, 'listening');
    address = `http://127.0.0.1:${proxy.address().port}${prefix}`;
  }
  const browserProfile = path.join(scratch, 'browser');
  browser = spawn(browserPath, ['--headless=new', '--disable-gpu', '--no-first-run', '--no-default-browser-check', '--remote-debugging-address=127.0.0.1', '--remote-debugging-port=0', `--user-data-dir=${browserProfile}`, 'about:blank'], { stdio: 'ignore' });
  browser.on('error', error => { launchError = error; });
  const debugPort = await waitFor(() => {
    if (launchError) throw launchError;
    try { return fs.readFileSync(path.join(browserProfile, 'DevToolsActivePort'), 'utf8').split('\n')[0]; }
    catch { return null; }
  }, 'browser debug port');
  const pages = await (await fetch(`http://127.0.0.1:${debugPort}/json`)).json();
  socket = new WebSocket(pages.find(page => page.type === 'page').webSocketDebuggerUrl);
  await once(socket, 'open');
  let id = 0;
  let acceptConfirmation = true;
  const pending = new Map(), errors = [];
  const send = (method, params = {}) => new Promise((resolve, reject) => {
    pending.set(++id, { resolve, reject });
    socket.send(JSON.stringify({ id, method, params }));
  });
  socket.addEventListener('message', event => {
    const response = JSON.parse(event.data), request = pending.get(response.id);
    if (request) {
      pending.delete(response.id);
      response.error ? request.reject(new Error(response.error.message)) : request.resolve(response.result);
    }
    if (response.method === 'Runtime.exceptionThrown') errors.push(response.params.exceptionDetails);
    if (response.method === 'Page.javascriptDialogOpening') void send('Page.handleJavaScriptDialog', { accept: acceptConfirmation });
  });
  const evaluate = async expression => {
    const result = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description || result.exceptionDetails.text);
    return result.result.value;
  };
  const ready = () => waitFor(() => evaluate('!document.body.hasAttribute("aria-busy")'), 'UI operation');
  const fill = (selector, value) => evaluate(`document.querySelector(${JSON.stringify(selector)}).value = ${JSON.stringify(value)}`);
  const click = selector => evaluate(`document.querySelector(${JSON.stringify(selector)}).click()`);
  const importCodexKey = async key => {
    await fill('#import-json', JSON.stringify({ auth_mode: 'apikey', OPENAI_API_KEY: key }));
    await evaluate('document.querySelector("#import-form").requestSubmit()');
    await ready();
  };
  const activeAccount = () => evaluate('document.querySelector(".active-account:not([hidden])")?.closest(".account").querySelector(".account-id").textContent');
  const switchButton = '[data-action="switch"]:not([hidden])';
  await send('Page.enable');
  await send('Runtime.enable');
  await send('Page.navigate', { url: address });
  // Module scripts attach form handlers after parsing. Submitting while only
  // the first part of the HTML exists can trigger native form navigation.
  await waitFor(() => evaluate('document.readyState === "complete" && !!document.querySelector("#connect-form")'), 'login form handlers');
  await fill('#token', 'incorrect');
  await evaluate('document.querySelector("#connect-form").requestSubmit()');
  await ready();
  assert.match(await evaluate('document.querySelector("#status").textContent'), /access token/);
  await fill('#token', token);
  await evaluate('document.querySelector("#connect-form").requestSubmit()');
  await ready();
  assert.equal(await evaluate('document.querySelector("#workspace").hidden'), false);
  assert.equal(await evaluate('document.querySelector("#restart-codex").hidden'), false);

  // Exercise device sign-in UI without contacting OpenAI or using real credentials.
  await evaluate(`
    window.originalFetch = window.fetch;
    window.deviceLoginResult = 'pending';
    window.deviceLoginRequests = [];
    window.fetch = async (url, options) => {
      if (!String(url).includes('accounts/codex/login/')) return window.originalFetch(url, options);
      window.deviceLoginRequests.push({ url, body: options.body });
      if (String(url).endsWith('/start')) return Response.json({ loginId: 'browser-fixture', userCode: 'ABCD-12345', verificationUrl: 'https://auth.openai.com/codex/device', pollIntervalSeconds: 5 });
      if (String(url).endsWith('/cancel')) return Response.json({ ok: true });
      if (window.deviceLoginResult === 'expired') return Response.json({ error: 'Codex sign-in expired.' }, { status: 400 });
      return Response.json({ status: window.deviceLoginResult });
    };
  `);
  assert.equal(await evaluate('document.querySelector("#codex-add").hidden'), false);
  await click('#codex-sign-in');
  await ready();
  assert.equal(await evaluate('document.querySelector("#codex-device-code").value'), 'ABCD-12345');
  assert.equal(await evaluate('document.querySelector("#codex-sign-in-details").hidden'), false);
  await click('#codex-sign-in-cancel');
  await ready();
  assert.equal(await evaluate('document.querySelector("#codex-device-code").value'), '');
  assert.ok(await evaluate('window.deviceLoginRequests.some(r => r.url.endsWith("/cancel") && JSON.parse(r.body).login_id === "browser-fixture")'));
  await click('#codex-sign-in');
  await ready();
  await evaluate('window.deviceLoginResult = "completed"');
  await waitFor(() => evaluate('document.querySelector("#status").textContent === "Codex account added."'), 'device sign-in completion');
  assert.equal(await evaluate('document.querySelector("#codex-sign-in-details").hidden'), true);
  await click('#codex-sign-in');
  await ready();
  await evaluate('window.deviceLoginResult = "expired"');
  await waitFor(() => evaluate('document.querySelector("#status").textContent.includes("expired")'), 'device sign-in expiry');
  assert.equal(await evaluate('document.querySelector("#codex-device-code").value'), '');
  await evaluate('window.fetch = window.originalFetch');

  await importCodexKey('sk-browser-test-fake-key');
  assert.equal(await evaluate('document.querySelectorAll(".account").length'), 1);
  assert.equal(await evaluate('document.body.textContent.includes("sk-browser-test-fake-key")'), false);
  assert.equal(await activeAccount(), undefined);
  assert.equal(await evaluate(`document.querySelector('${switchButton}').textContent`), 'Switch to this account');
  await click('[data-action="cli-command"]');
  await ready();
  assert.equal(await evaluate('document.querySelector("#codex-launch").hidden'), false);
  const launchCommand = await evaluate('document.querySelector("#codex-command").value');
  const instances = path.join(scratch, 'accounts', 'instances', 'codex');
  const [instance] = fs.readdirSync(instances);
  assert.match(instance, /^cli-[0-9a-f]{12}$/);
  assert.ok(launchCommand.endsWith(`CODEX_HOME='${path.join(instances, instance)}' codex -c 'cli_auth_credentials_store="file"'`));
  assert.equal(JSON.parse(fs.readFileSync(path.join(instances, instance, 'auth.json'), 'utf8')).OPENAI_API_KEY, 'sk-browser-test-fake-key');
  assert.equal(fs.existsSync(path.join(scratch, 'codex', 'auth.json')), false);
  await evaluate('navigator.clipboard.writeText = async value => { window.copiedCommand = value; }');
  await click('#copy-command');
  assert.equal(await evaluate('window.copiedCommand'), launchCommand);
  await click(switchButton);
  await ready();
  assert.match(await evaluate('document.querySelector("#status").textContent'), /Default account updated/);
  assert.equal(JSON.parse(fs.readFileSync(path.join(scratch, 'codex', 'auth.json'), 'utf8')).OPENAI_API_KEY, 'sk-browser-test-fake-key');
  const firstAccount = await activeAccount();
  assert.ok(firstAccount);
  await importCodexKey('sk-browser-second-fake-key');
  assert.equal(await activeAccount(), firstAccount);
  acceptConfirmation = false;
  await click(switchButton);
  await ready();
  assert.equal(await activeAccount(), firstAccount);
  assert.equal(JSON.parse(fs.readFileSync(path.join(scratch, 'codex', 'auth.json'), 'utf8')).OPENAI_API_KEY, 'sk-browser-test-fake-key');
  acceptConfirmation = true;
  await click(switchButton);
  await ready();
  assert.ok(await activeAccount());
  assert.notEqual(await activeAccount(), firstAccount);
  assert.equal(await evaluate('document.querySelectorAll(".active-account:not([hidden])").length'), 1);
  assert.equal(JSON.parse(fs.readFileSync(path.join(scratch, 'codex', 'auth.json'), 'utf8')).OPENAI_API_KEY, 'sk-browser-second-fake-key');
  acceptConfirmation = false;
  await click('[data-action="bin"]');
  await ready();
  assert.equal(await evaluate('document.querySelectorAll(".account").length'), 2);
  acceptConfirmation = true;
  await click('[data-action="bin"]');
  await ready();
  assert.equal(await evaluate('document.querySelectorAll(".account").length'), 1);
  assert.match(await evaluate('document.querySelector("#status").textContent'), /moved to bin/);
  await evaluate('document.querySelector("#bin-panel").open = true');
  assert.equal(await evaluate('document.querySelectorAll("#bin-accounts button").length'), 1);
  await click('#bin-accounts button');
  await ready();
  assert.equal(await evaluate('document.querySelectorAll(".account").length'), 2);
  assert.equal(await evaluate('document.querySelectorAll("#bin-accounts button").length'), 0);
  assert.equal(JSON.parse(fs.readFileSync(path.join(scratch, 'codex', 'auth.json'), 'utf8')).OPENAI_API_KEY, 'sk-browser-second-fake-key');
  assert.equal(fs.existsSync(restartLog), false);
  if (process.platform !== 'win32') {
    acceptConfirmation = false;
    await click('#restart-codex');
    await ready();
    assert.equal(fs.existsSync(restartLog), false);
    acceptConfirmation = true;
    await click('#restart-codex');
    await ready();
    assert.match(await evaluate('document.querySelector("#status").textContent'), /Codex restarted/);
    assert.equal(fs.readFileSync(restartLog, 'utf8'), 'app-server\ndaemon\nrestart\n');
  }
  assert.equal(await evaluate('document.querySelector("#service-status").textContent'), 'Stopped');
  await click('#service-accounts button');
  await ready();
  assert.match(await evaluate('document.querySelector("#service-accounts").textContent'), /In pool/);
  assert.equal(await evaluate('document.querySelector("#service-scope").value'), 'localhost');
  await evaluate('document.querySelector("#service-scope").value = "lan"');
  await fill('#service-port', '0');
  await click('#service-save');
  await ready();
  assert.match(await evaluate('document.querySelector("#status").textContent'), /settings saved/);
  await click('#service-reload');
  await ready();
  assert.equal(await evaluate('document.querySelector("#service-scope").value'), 'lan');
  await click('#service-start');
  await ready();
  assert.equal(await evaluate('document.querySelector("#service-save").disabled'), true);
  assert.match(await evaluate('document.querySelector("#service-network-hint").textContent'), /server’s LAN IP/);
  assert.equal(await evaluate('document.querySelector("#service-status").textContent'), 'Running');
  await click('#service-connection');
  await ready();
  assert.match(await evaluate('document.querySelector("#service-key").value'), /^sk-cockpit-/);
  await click('#service-stop');
  await ready();
  assert.equal(await evaluate('document.querySelector("#service-status").textContent'), 'Stopped');
  assert.equal(await evaluate('document.querySelector("#service-save").disabled'), false);
  await evaluate('document.querySelector("#service-scope").value = "localhost"');
  await click('#service-save');
  await ready();
  await click('#service-accounts button');
  await ready();
  assert.equal(await evaluate('document.querySelectorAll(".account").length'), 2);
  await click('#refresh-all');
  await ready();
  await waitFor(() => evaluate('document.querySelector("#refresh-progress").textContent.startsWith("Finished")'), 'all account refresh');
  assert.match(await evaluate('document.querySelector("#refresh-progress").textContent'), /2\/2 accounts/);
  await fill('#search', 'no-match');
  await evaluate('document.querySelector("#search").dispatchEvent(new Event("input"))');
  assert.equal(await evaluate('document.querySelectorAll(".account").length'), 0);
  await fill('#search', '');
  await evaluate('document.querySelector("#search").dispatchEvent(new Event("input"))');
  assert.equal(await evaluate('document.querySelectorAll(".account").length'), 2);

  await click('[data-platform="cursor"]');
  await ready();
  assert.equal(await evaluate('document.querySelector("#restart-codex").hidden'), true);
  assert.equal(await evaluate('document.querySelector("#codex-launch").hidden'), true);
  const fixture = path.join(scratch, 'cursor.json');
  fs.writeFileSync(fixture, JSON.stringify({ email: 'browser@example.test', access_token: 'cursor-browser-test-secret' }));
  const { root: documentRoot } = await send('DOM.getDocument');
  const { nodeId } = await send('DOM.querySelector', { nodeId: documentRoot.nodeId, selector: '#import-file' });
  await send('DOM.setFileInputFiles', { nodeId, files: [fixture] });
  await waitFor(() => evaluate('document.querySelector("#status").textContent === "File ready to import."'), 'file contents');
  await ready();
  await evaluate('document.querySelector("#import-form").requestSubmit()');
  await ready();
  assert.equal(await evaluate('document.querySelector(".account h3")?.textContent'), 'browser@example.test',
    await evaluate('document.querySelector("#status").textContent'));
  await click('[data-platform="copilot"]');
  await ready();
  assert.equal(await evaluate('document.querySelector("#restart-codex").hidden'), true);
  assert.match(await evaluate('document.querySelector("#accounts").textContent'), /No GitHub Copilot accounts/);
  await click('[data-platform="codex"]');
  await ready();
  assert.equal(await evaluate('document.querySelector("#restart-codex").hidden'), false);
  await send('Emulation.setDeviceMetricsOverride', { width: 390, height: 844, deviceScaleFactor: 1, mobile: true });
  assert.equal(await evaluate('document.documentElement.scrollWidth <= window.innerWidth'), true);
  if (process.env.HEADLESS_WEB_SCREENSHOT) {
    const screenshot = await send('Page.captureScreenshot', { format: 'png', captureBeyondViewport: true });
    fs.writeFileSync(process.env.HEADLESS_WEB_SCREENSHOT, Buffer.from(screenshot.data, 'base64'));
  }
  await click('#disconnect');
  assert.equal(await evaluate('document.querySelector("#workspace").hidden'), true);
  assert.equal(await evaluate('document.querySelector("#service-key").value'), '');
  assert.equal(await evaluate('document.querySelector("#codex-command").value'), '');
  assert.equal(await evaluate('document.querySelector("#import-json").value'), '');
  assert.deepEqual(errors, []);
  if (proxy) {
    for (const asset of ['app.js', 'style.css']) {
      assert.ok(proxyRequests.some(request => request.url === `/proxy/1422/${asset}`), asset);
    }
    assert.ok(proxyRequests.some(request => request.method === 'GET' && request.url === '/proxy/1422/api/accounts/codex'));
    assert.ok(proxyRequests.some(request => request.method === 'POST' && request.url === '/proxy/1422/api/accounts/codex/import'));
    assert.ok(proxyRequests.filter(request => request.url.startsWith('/proxy/1422/api/'))
      .every(request => request.cookie === 'proxy-session=browser-test'));
    assert.ok(proxyRequests.every(request => request.url.startsWith('/proxy/1422/') || request.url === '/favicon.ico'));
    console.log('Proxy checks passed: relative assets and authenticated GET/POST requests under /proxy/1422/.');
  }
  console.log('Browser checks passed: authentication, Codex device sign-in (mocked), imports, file upload, switching, move to bin, restore, search, platform tabs, mobile layout, service pool, start/stop, all-account refresh, disconnect.');
}

main().catch(error => { console.error(error); process.exitCode = 1; }).finally(async () => {
  socket?.close();
  browser?.kill();
  server?.kill();
  if (proxy) {
    proxy.closeAllConnections();
    await new Promise(resolve => proxy.close(resolve));
  }
  await pause(500);
  fs.rmSync(scratch, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
});
