# Browser UI on headless Linux

Run Cockpit's account manager in a browser without Tauri, GTK, WebKit, a display
server, or Node.js on the host. Browser assets are embedded in `cockpit-cli`.
This initial web interface has a smaller feature set than the desktop app.

| Feature | Codex | Cursor | GitHub Copilot |
| --- | --- | --- | --- |
| List and search saved accounts | Yes | Yes | Yes |
| Import Cockpit account JSON | Yes | Yes | Yes |
| Add an account with device-code sign-in | Yes | — | — |
| Move saved accounts to bin and restore them | Yes | Yes | Yes |
| Refresh tokens/quota through the shared core | Yes | Yes | Yes |
| Show available cached quota percentages | Yes | Yes | Yes |
| Switch the server's default client profile | Yes | Yes, with Cursor installed | Desktop required |
| Identify the active account in the server's default profile | Yes | Yes | — |
| Prepare an account's CLI instance and copy its launch command | Yes | — | — |
| Manage a headless API service pool and start/stop its gateway | Yes | — | — |
| Reload status for all saved accounts in one batch | Yes | Yes | Yes |

Browser callback OAuth sign-in, desktop windows/tray, automatic refresh jobs, other providers,
instance editing, and advanced desktop gateway features are not included in this web
interface. Import accounts exported by Cockpit; Codex also accepts `auth.json`.
On the **Codex** tab, select **Add account**, open **Codex device sign-in**,
and enter the displayed one-time code. Complete sign-in in the new tab; Cockpit
checks authorization automatically and saves the account on the server. Enable
device code authorization in ChatGPT security settings if prompted. The code
expires after 15 minutes. **Cancel sign-in** discards the pending login.
Device sign-in needs outbound access to OpenAI from the server and does not
require a callback port, a server browser, or an installed Codex CLI. Disconnecting
cancels the pending login. After reloading, select **Add account** again to
resume the pending sign-in with the same code. Existing JSON imports remain available for every supported provider.

Quota information remains unchanged until you select **Refresh quota** or **Reload all account status**.

## Install a Debian package

From your repository's GitHub Releases page, open a `web-v<version>` release and
download `SHA256SUMS.txt` and the `cockpit-web_<version>_<arch>.deb` for your
architecture. Run `dpkg --print-architecture` to check your architecture. For
example, with version `1.5.11` on `amd64`:

```sh
grep -F '  cockpit-web_1.5.11_amd64.deb' SHA256SUMS.txt | sha256sum -c -
sudo apt install ./cockpit-web_1.5.11_amd64.deb
cockpit-cli serve
```

The `amd64` package is built and tested on Ubuntu 22.04. The `arm64` package is
built and tested on Ubuntu 24.04. A Debian or Ubuntu host needs compatible runtime
packages, which `apt` resolves when you install the `.deb`.

To publish a version, open **Actions → Release headless web for Linux → Run
workflow** once the workflow is on the default branch. Select a branch that
contains the workflow, enter a version such as `1.5.11`, and click **Run
workflow**. Both architectures must pass verification before the workflow
publishes `web-v1.5.11` for the selected commit.

## Download CI packages or build from source

The **Headless browser UI** GitHub Actions workflow builds and tests Debian
packages on Ubuntu 22.04 for amd64 and Ubuntu 24.04 for arm64. Pull requests run
the same build and tests. Browser interaction tests run on amd64.

On a successful push or manual run, download and unzip `cockpit-web-ci-deb` from
the workflow run's **Artifacts** section. The download includes both
`cockpit-web_<version>_<arch>.deb` files and `SHA256SUMS.txt`. The workflow keeps
downloads from up to 10 runs, and each download expires after 14 days.

From the extracted directory, verify both checksums before installing the
package for your architecture:

```sh
sha256sum -c SHA256SUMS.txt &&
  sudo apt install ./cockpit-web_*_"$(dpkg --print-architecture)".deb
cockpit-cli serve
```

Build from this branch with a Rust toolchain and the system OpenSSL development
packages. On Ubuntu/Debian:

```sh
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libssl-dev
cargo build --locked --release --package cockpit-cli
./target/release/cockpit-cli serve
```

## Run the web server

The server prints its address, `http://127.0.0.1:1422`, and a randomly generated
access token. Open the address and enter that token. It changes after every restart.
For a fixed token, set `COCKPIT_WEB_TOKEN` to a strong random value containing at
least 32 printable ASCII characters without spaces. The supplied value is not
printed. Use `--port 2422` to choose another port.

Run as the OS user whose accounts and client profiles you want to manage. Set
`COCKPIT_TOOLS_DATA_DIR` to select an explicit data directory, especially when
sharing a profile with the desktop app or using a development build:

```sh
COCKPIT_TOOLS_DATA_DIR="$HOME/cockpit-data" ./target/release/cockpit-cli serve
```

Select **Switch to this account** on the Codex or Cursor tab and confirm. The
**Active** badge marks the saved account that matches the server's default
client profile. Use **Reload list** to check for changes made outside the web UI.
Switching changes client files on the server under that OS user. Running clients
may need to be restarted to pick up the change.
On the Codex tab, select **Restart Codex** to restart the background server for
the same profile. Connected Codex sessions may need to reconnect.
If Codex uses a non-default home, start the server with the same `CODEX_HOME` as
that client to switch its account and restart its daemon.

To launch an account in its own Codex home, select **CLI command** on that
account, then **Copy command**. Cockpit prepares the account in a bound CLI
instance, creating one under `instances/codex/cli-*` in the Cockpit data
directory when needed. Run the command in a shell on the server. It uses that
instance's `CODEX_HOME` and adds loopback addresses to the shell's proxy bypass
lists.

Select **Move to bin** on a saved account and confirm to remove it from the saved
list. Open **Bin** below the list to restore it. Bin entries keep a complete,
encrypted account snapshot in the server's Cockpit data directory, separate from
the desktop recycle bin. Restoring keeps the saved identity and rejects an
account that already exists, preserving both copies. Moving an active account
does not sign the server's client out or change its login files. Codex accounts
are also removed from the headless API service pool; restoring an account does
not add it back to the pool.

## API service and refreshing all accounts

The **API Service** panel runs a gateway inside `cockpit-cli serve`; no desktop
application, GTK, or display server is required. Import saved Codex accounts,
select **Add to pool**, then **Start service**. The panel shows the actual
listener status, its local Base URL, and every pool member. **Reload status**
checks it immediately; visible pages also poll automatically.

Select **Show connection details** and **Copy API key** to configure your API
client with the displayed Base URL and service key. This key is independent of
the browser access token. Connection details require browser authentication;
ordinary status responses exclude keys and upstream credentials.

The service defaults to **Local only** (`127.0.0.1`). To allow LAN API clients,
stop the service, select **Local + LAN**, choose an **API port**, select **Save
settings**, then start it again. LAN mode binds to all IPv4 interfaces
(`0.0.0.0`). On other devices, replace `127.0.0.1` in the displayed Base URL with
the server's LAN IP and use the service API key. Allow the chosen port through
the host firewall as needed. Port `0` assigns an available port on the next start;
the assigned port is then saved. In Local only mode, forward the displayed port
through SSH for remote API clients. **Stop service** stops inference while
leaving the browser UI available. **Remove from pool** keeps the saved account and credentials.

The headless gateway supports `GET /v1/models`, `POST /v1/responses`, and
`POST /v1/chat/completions`, including streaming. Responses accounts and Codex
OAuth accounts use Responses; Chat Completions providers use their native
endpoint. Chat Completions requests prefer usable native Chat Completions pool
members, then fall back to Responses members with protocol translation. This
adapter supports text messages, conversation history, function tools, tool choice,
parallel tool calls, streaming text/function arguments, and non-streaming replies.
Tool call IDs are preserved for subsequent tool results. Unsupported content
(such as images/audio), multiple choices and unsupported request parameters return
400 rather than being silently discarded. Native routes keep their existing behavior.

The adapter maps `max_tokens`/`max_completion_tokens` to `max_output_tokens` for
API-key Responses providers. **Codex OAuth does not support an output token limit**;
that field is omitted for OAuth accounts, so a client's token cap is not enforced
there. Sampling parameters are forwarded; an upstream that does not support them
can reject the request. Nonzero frequency/presence penalties are rejected locally.
The adapter also recognizes SSE when an upstream omits `Content-Type`.
Streaming clients receive `[DONE]` only after successful upstream completion;
failed or interrupted streams terminate without a successful finish marker.
`GET /v1/models` always returns the OpenAI `object: list` / `data` shape and excludes
upstream instruction metadata. A model list is account-specific and does not
establish that an unlisted model can or cannot be used.

Eligible accounts rotate per request, and credentials refresh through
the shared account store. A possibly executed request is never replayed against
another account. Provider failures retain their HTTP status with a generic
error message; use individual account refresh to diagnose authorization issues.

This is a separate headless pool, stored in `headless_api_service.json` in the
selected Cockpit data directory with user-only permissions. It does not alter
the desktop gateway's configuration or take over client profiles. The assigned
port, access scope, pool, service key, and enabled preference persist. An enabled
gateway restarts with `cockpit-cli serve`; exiting the web process also stops its gateway.
Existing configuration files without `access_scope` keep Local only access.
For file-based setup, stop the web process and set `"access_scope": "lan"` and
`"port": 1455` in `headless_api_service.json`, preserving its other fields.
The browser management server continues to use loopback and SSH/code-server
access independently of this API gateway setting.
Only one web process can own a data directory at a time. A busy configured port
produces a visible error instead of silently moving the service.

Agent identity, ChatGPT web sessions, linked desktop-only credentials, protocol
conversion beyond the Chat-to-Responses adapter, desktop account proxies, named pools, budgets, and advanced desktop
routing are outside this headless gateway. Unsupported account types show a
reason and cannot be added. Direct account proxy URLs are honored.

**Reload all account status** refreshes every saved account across **Codex,
Cursor, and GitHub Copilot**, including accounts outside the service pool,
current platform tab, or search filter. It runs in the background, shows progress
and individual results, and continues after failures. Existing provider refresh
functions control the available quota/status information; API key accounts may
have no provider quota to display. Requests run one account at a time, each with
a 90-second deadline. Duplicate batches are rejected. Failed refreshes retain
saved credentials and prior quota data where the provider refresh supports it.
The final results remain available until another batch or server restart.

Management endpoints use the existing bearer token and origin checks:

- `POST /api/accounts/codex/login/start`: request a device code (one pending login).
- `POST /api/accounts/codex/login/poll` and `/cancel`: send `{"login_id":"…"}`
  from the start response's `loginId`. Poll returns `pending` or `completed`;
  completed credentials are saved server-side and excluded from the response.
- `POST /api/accounts/{platform}/{account_id}/bin`: move a saved account to bin.
- `GET /api/accounts/{platform}/bin`: list bin summaries without credentials.
- `POST /api/accounts/{platform}/bin/{entry_id}/restore`: restore a bin entry.
  Platforms are `codex`, `cursor`, and `copilot`.
- `GET /api/api-service`: status and saved account eligibility/membership.
- `GET /api/api-service/connection`: service Base URL and key.
- `POST /api/api-service/start` and `/stop`: lifecycle controls.
- `POST /api/api-service/config`: while stopped, save
  `{"access_scope":"lan","port":1455}` (scope: `localhost` or `lan`, port: 0–65535).
  Invalid settings return 400; changes while running return 409.
- `POST /api/api-service/accounts/add` and `/remove`: JSON `account_ids` arrays.
- `POST /api/accounts/refresh-all`: start a refresh batch.
- `GET /api/accounts/refresh-all`: progress and per-account results.

## Open from another computer

The server listens only on IPv4 loopback. Forward its port over SSH:

```sh
ssh -N -L 1422:127.0.0.1:1422 user@linux-server
```

Then open `http://127.0.0.1:1422` on your computer and enter the server's access
token. If port `1422` is already in use on your computer, forward local port
`2422` to the server's port `1422`:

```sh
ssh -N -L 2422:127.0.0.1:1422 user@linux-server
```

Open `http://127.0.0.1:2422` or `http://localhost:2422` for this tunnel.

### Through code-server

Run `cockpit-cli serve` on the same machine as code-server, then open
`https://your-code-server-domain/proxy/1422/` and enter Cockpit's access token.
Keep the trailing slash so relative asset and API URLs resolve under the proxy
path. No hostname flag or environment variable is required. The standard
code-server proxy strips `/proxy/1422/` before forwarding and must preserve the
browser's Host header for Origin checks. HTTPS can terminate at the proxy;
Cockpit continues to listen on `127.0.0.1` over HTTP. API requests include
same-origin cookies for code-server's session authentication, in addition to
Cockpit's access token.

## Access and storage

- Every account API request requires the access token in an Authorization header.
  The UI keeps the token in tab memory and clears it on disconnect. Reloading
  requires connecting again.
- The server accepts any syntactically valid hostname. When Origin is present,
  it must use HTTP or HTTPS and match Host's hostname and effective port.
  Forwarded headers do not override these checks. It does not enable CORS and
  serves only three embedded assets. It does not expose filesystem browsing or
  arbitrary commands.
- Account list responses include explicitly selected summary fields, never stored
  credentials. Imports intentionally send credentials to the server and use the
  existing shared core storage. Requests are limited to 1 MiB.
- Account operations are serialized within the web server. Avoid concurrent
  changes from another Cockpit process to the same profile.
- Press Ctrl+C to stop the server.

## Validation

```sh
cargo test --locked --package cockpit-cli --test web_server
```

The integration tests start the actual CLI with temporary account and Codex
directories. They cover static assets, authentication, origin/host checks, import
limits, account import and credential filtering, and headless Codex switching.
They do not contact providers or require real credentials. Live quota refresh
requires valid provider credentials and network access.

For browser interaction checks, install Node.js 22+ and a Chromium-based browser:

```sh
HEADLESS_WEB_BROWSER=/path/to/chromium npm run test:web
```

To run the same checks through a local code-server-style path proxy:

```sh
HEADLESS_WEB_PROXY=1 HEADLESS_WEB_BROWSER=/path/to/chromium npm run test:web
```

This covers login, Codex device sign-in UI with mocked provider responses, imports
(including file upload), switching, search, platform
tabs, mobile layout, and disconnect against an isolated server profile. No npm
dependencies are required by the browser test itself.
