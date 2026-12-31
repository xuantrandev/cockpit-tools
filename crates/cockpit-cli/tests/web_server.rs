use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const TOKEN: &str = "cockpit-test-only-access-token-1234567890";
const CODEX_PROFILE: &str = "codex user's $profile";

struct TestServer {
    child: Child,
    port: u16,
    _profile: tempfile::TempDir,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl TestServer {
    fn start() -> Self {
        Self::start_with(|_, _| {})
    }

    fn start_with(configure: impl FnOnce(&mut Command, &std::path::Path)) -> Self {
        let profile = tempfile::Builder::new()
            .prefix("cockpit user's ")
            .tempdir()
            .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cockpit-cli"));
        command
            .args(["serve", "--port", "0"])
            .env("COCKPIT_WEB_TOKEN", TOKEN)
            .env("COCKPIT_TOOLS_DATA_DIR", profile.path())
            .env("CODEX_HOME", profile.path().join(CODEX_PROFILE))
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        configure(&mut command, profile.path());
        let mut child = command.spawn().unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut address = String::new();
        stderr.read_line(&mut address).unwrap();
        let port = address
            .trim()
            .rsplit(':')
            .next()
            .unwrap()
            .parse()
            .expect("server startup address");
        // Keep draining logs so the child cannot block on a full stderr pipe.
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        });
        Self {
            child,
            port,
            _profile: profile,
        }
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, String, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
            request.push_str(&format!("Host: 127.0.0.1:{}\r\n", self.port));
        }
        for (key, value) in headers {
            request.push_str(&format!("{key}: {value}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        stream.write_all(body.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, head.into(), body.into())
    }

    fn api(&self, method: &str, path: &str, body: &str) -> (u16, Value) {
        let auth = format!("Bearer {TOKEN}");
        let (status, _, body) = self.request(
            method,
            path,
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            body,
        );
        (status, serde_json::from_str(&body).unwrap())
    }
}

#[cfg(unix)]
#[test]
fn restarts_only_the_default_codex_profile_on_an_explicit_authorized_request() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start_with(|command, root| {
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        let codex = bin.join("codex");
        fs::write(
            &codex,
            r#"#!/bin/sh
printf '%s\n' "$CODEX_HOME" "$@" "${COCKPIT_WEB_TOKEN-unset}" >> "$CODEX_HOME/restart.log"
if [ -f "$CODEX_HOME/fail-restart" ]; then
    printf '%s\n' 'private CLI diagnostics' >&2
    exit 1
fi
printf '%s\n' '{"status":"restarted","pid":42}'
"#,
        )
        .unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
        command.env("PATH", bin).env("HOME", root);
    });
    let root = server._profile.path();
    let home = root.join(CODEX_PROFILE);
    let log = home.join("restart.log");
    let endpoint = "/api/accounts/codex/restart-daemon";
    let auth = format!("Bearer {TOKEN}");
    assert_eq!(
        server
            .request(
                "POST",
                endpoint,
                &[("Content-Type", "application/json")],
                "{}"
            )
            .0,
        401
    );
    assert_eq!(
        server
            .request(
                "POST",
                endpoint,
                &[
                    ("Authorization", &auth),
                    ("Content-Type", "application/json"),
                    ("Origin", "https://unrelated.example"),
                ],
                "{}",
            )
            .0,
        403
    );
    assert_eq!(server.api("GET", endpoint, "").0, 405);
    assert_eq!(
        server
            .api("POST", "/api/accounts/cursor/restart-daemon", "{}")
            .0,
        405
    );
    let (status, _) = server.api(
        "POST",
        "/api/accounts/codex/import",
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-restart-test-only"}"#,
    );
    assert_eq!(status, 200);
    let (_, list) = server.api("GET", "/api/accounts/codex", "");
    let id = list["accounts"][0]["id"].as_str().unwrap();
    assert_eq!(
        server
            .api("POST", &format!("/api/accounts/codex/{id}/switch"), "{}")
            .0,
        200
    );
    assert!(!log.exists());

    let expected = format!("{}\napp-server\ndaemon\nrestart\nunset\n", home.display());
    assert_eq!(
        server.api("POST", endpoint, "{}"),
        (200, json!({"ok": true}))
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), expected);

    let fallback = root.join(".local/bin");
    fs::create_dir_all(&fallback).unwrap();
    fs::rename(root.join("bin/codex"), fallback.join("codex")).unwrap();
    fs::write(home.join("fail-restart"), "").unwrap();
    let (status, body) = server.api("POST", endpoint, "{}");
    assert_eq!(status, 502);
    assert!(body["error"].as_str().unwrap().contains("restart failed"));
    assert!(!body.to_string().contains("private CLI diagnostics"));
    assert_eq!(fs::read_to_string(&log).unwrap(), expected.repeat(2));

    fs::remove_file(fallback.join("codex")).unwrap();
    let (status, body) = server.api("POST", endpoint, "{}");
    assert_eq!(status, 503);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("Codex CLI was not found"));
}

#[test]
fn accepts_browser_hosts_with_a_forwarded_port() {
    let server = TestServer::start();
    let forwarded_port = if server.port == 2422 { 2423 } else { 2422 };
    let auth = format!("Bearer {TOKEN}");
    for host in [
        format!("127.0.0.1:{forwarded_port}"),
        format!("localhost:{forwarded_port}"),
        "127.0.0.1".into(),
        "localhost".into(),
        "localhost.example:2422".into(),
        "192.0.2.1:2422".into(),
        "[::1]:2422".into(),
    ] {
        let origin = format!("http://{host}");
        let host_header = ("Host", host.as_str());
        let origin_header = ("Origin", origin.as_str());
        let browser_headers = [host_header, origin_header];
        let api = "/api/accounts/codex";
        assert_eq!(server.request("GET", "/", &browser_headers, "").0, 200);
        assert_eq!(server.request("GET", api, &browser_headers, "").0, 401);
        let headers = [host_header, origin_header, ("Authorization", &auth)];
        let (status, _, body) = server.request("GET", api, &headers, "");
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["accounts"],
            json!([])
        );
    }

    let host = format!("localhost:{forwarded_port}");
    let other_origin = format!("http://localhost:{}", server.port);
    let headers = [("Host", host.as_str()), ("Origin", other_origin.as_str())];
    assert_eq!(server.request("GET", "/", &headers, "").0, 403);

    for host in [
        "localhost:",
        "localhost:0",
        "localhost:+2422",
        "localhost:65536",
        "localhost:2422:1422",
        "",
        "user@dev.example",
        "dev.example/path",
        "dev.example?query",
        "dev.example#fragment",
        "dev.example\\path",
        "dev..example",
        "-dev.example",
        "dev-.example",
        "[invalid]:2422",
        "::1",
    ] {
        let (status, _, body) = server.request("GET", "/", &[("Host", host)], "");
        assert_eq!(status, 403, "{host}");
        assert_eq!(body, r#"{"error":"Invalid Host header"}"#, "{host}");
    }
}

#[test]
fn accepts_proxy_hosts_and_matching_http_or_https_origins() {
    let server = TestServer::start();
    let auth = format!("Bearer {TOKEN}");
    for (host, origin) in [
        ("dev-gg.xuantran.uk", "https://dev-gg.xuantran.uk"),
        ("dev-gg.xuantran.uk:443", "https://dev-gg.xuantran.uk"),
        ("dev-gg.xuantran.uk", "https://dev-gg.xuantran.uk:443"),
        ("dev.example:80", "http://dev.example"),
        ("DEV.example", "https://dev.EXAMPLE"),
        ("dev.example:8443", "https://dev.example:8443"),
    ] {
        let headers = [("Host", host), ("Origin", origin)];
        assert_eq!(server.request("GET", "/", &headers, "").0, 200);
        let api = "/api/accounts/codex";
        assert_eq!(server.request("GET", api, &headers, "").0, 401);
        let headers = [("Host", host), ("Origin", origin), ("Authorization", &auth)];
        assert_eq!(server.request("GET", api, &headers, "").0, 200);
    }
    assert_eq!(
        server.request("GET", "/", &[("Host", "any.example")], "").0,
        200
    );
    assert_eq!(
        server
            .request(
                "GET",
                "/api/accounts/codex",
                &[
                    ("Host", "any.example"),
                    ("Authorization", "Bearer incorrect")
                ],
                ""
            )
            .0,
        401
    );
    for origin in [
        "https://attacker.example",
        "https://dev.example.attacker.example",
        "https://dev.example:8443",
        "https://dev.example:80",
        "https://dev.example/",
        "https://dev.example?query",
        "https://user@dev.example",
        "null",
        "ftp://dev.example",
    ] {
        let headers = [
            ("Host", "dev.example"),
            ("Origin", origin),
            ("Authorization", &auth),
        ];
        assert_eq!(
            server.request("GET", "/api/accounts/codex", &headers, "").0,
            403,
            "{origin}"
        );
    }
    let headers = [
        ("Host", "dev.example"),
        ("Origin", "https://attacker.example"),
        ("X-Forwarded-Host", "attacker.example"),
        ("X-Forwarded-Proto", "https"),
    ];
    assert_eq!(server.request("GET", "/", &headers, "").0, 403);
}

#[test]
fn serves_embedded_assets_and_enforces_http_boundaries() {
    let server = TestServer::start();
    for path in ["/", "/app.js", "/style.css"] {
        let (status, headers, body) = server.request("GET", path, &[], "");
        assert_eq!(status, 200, "{path}");
        assert!(headers.to_lowercase().contains("content-security-policy:"));
        assert!(!body.is_empty());
        assert!(!body.contains(TOKEN));
    }
    assert_eq!(server.request("GET", "/api/accounts/codex", &[], "").0, 401);
    assert_eq!(
        server
            .request(
                "GET",
                "/api/accounts/codex",
                &[("Authorization", "Bearer incorrect")],
                ""
            )
            .0,
        401
    );
    assert_eq!(
        server
            .request("GET", "/", &[("Origin", "https://attacker.example")], "")
            .0,
        403
    );
    assert_eq!(server.request("GET", "/../Cargo.toml", &[], "").0, 404);
    let auth = format!("Bearer {TOKEN}");
    assert_eq!(
        server
            .request(
                "POST",
                "/api/accounts/codex/import",
                &[("Authorization", &auth)],
                "{}"
            )
            .0,
        415
    );
    let oversized = " ".repeat(1024 * 1024 + 1);
    assert_eq!(
        server
            .api("POST", "/api/accounts/codex/import", &oversized)
            .0,
        413
    );
    assert_eq!(server.api("GET", "/api/accounts/unknown", "").0, 404);
    assert_eq!(
        server
            .api("POST", "/api/accounts/codex/missing/switch", "{}")
            .0,
        404
    );
    for platform in ["codex", "cursor", "copilot"] {
        let (status, list) = server.api("GET", &format!("/api/accounts/{platform}"), "");
        assert_eq!(status, 200, "{list}");
        assert_eq!(list["accounts"], json!([]));
        assert_eq!(list.get("active_account_id"), Some(&Value::Null));
        assert_eq!(
            server
                .api("POST", &format!("/api/accounts/{platform}/import"), "{")
                .0,
            400
        );
    }
}

#[test]
fn imports_accounts_without_returning_credentials_and_switches_codex_headlessly() {
    let server = TestServer::start();
    let api_key = "sk-test-only-import-key-never-use";
    let (status, result) = server.api(
        "POST",
        "/api/accounts/codex/import",
        &json!({"auth_mode": "apikey", "OPENAI_API_KEY": api_key}).to_string(),
    );
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["imported"], 1);
    let (status, list) = server.api("GET", "/api/accounts/codex", "");
    assert_eq!(status, 200);
    assert!(!list.to_string().contains(api_key));
    assert_eq!(list["active_account_id"], Value::Null);
    let id = list["accounts"][0]["id"].as_str().unwrap();
    let cli_endpoint = format!("/api/accounts/codex/{id}/cli-command");
    let instances = server._profile.path().join("instances/codex");
    let (status, prepared) = server.api("POST", &cli_endpoint, "{}");
    assert_eq!(status, 200, "{prepared}");
    assert!(!prepared.to_string().contains(api_key));
    let mut entries = std::fs::read_dir(&instances).unwrap();
    let instance = entries.next().unwrap().unwrap().path();
    assert!(entries.next().is_none());
    assert!(instance
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("cli-"));
    let instance_auth: Value =
        serde_json::from_reader(std::fs::File::open(instance.join("auth.json")).unwrap()).unwrap();
    assert_eq!(instance_auth["OPENAI_API_KEY"], api_key);
    assert_eq!(
        server.api("POST", &cli_endpoint, "{}"),
        (200, prepared.clone())
    );
    let (status, result) = server.api("POST", &format!("/api/accounts/codex/{id}/switch"), "{}");
    assert_eq!(status, 200, "{result}");
    let codex_home = server._profile.path().join(CODEX_PROFILE);
    let auth_path = codex_home.join("auth.json");
    let auth: Value = serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
    assert_eq!(auth["OPENAI_API_KEY"], api_key);
    let (_, list) = server.api("GET", "/api/accounts/codex", "");
    assert_eq!(list["active_account_id"], id);
    #[cfg(unix)]
    {
        let launch = prepared["launch_command"].as_str().unwrap();
        let assignments = launch
            .strip_suffix(r#" codex -c 'cli_auth_credentials_store="file"'"#)
            .unwrap();
        let output = Command::new("/bin/sh")
            .args([
                "-c",
                &format!(r#"{assignments} /bin/sh -c 'printf "%s\n" "$CODEX_HOME" "$NO_PROXY" "$no_proxy"'"#),
            ])
            .env("NO_PROXY", "upper.example")
            .env("no_proxy", "lower.example")
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let bypass = "upper.example,lower.example,127.0.0.1,127.0.0.0/8,localhost,::1,::1/128";
        assert_eq!(
            stdout,
            format!("{}\n{bypass}\n{bypass}\n", instance.display())
        );
    }

    let second_key = "sk-second-test-only-import-key-never-use";
    let (status, result) = server.api(
        "POST",
        "/api/accounts/codex/import",
        &json!({"auth_mode": "apikey", "OPENAI_API_KEY": second_key}).to_string(),
    );
    assert_eq!(status, 200, "{result}");
    let (_, list) = server.api("GET", "/api/accounts/codex", "");
    assert_eq!(list["active_account_id"], id);
    let second_id = list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|account| account["id"].as_str().unwrap())
        .find(|candidate| *candidate != id)
        .unwrap();
    let (status, second_prepared) = server.api(
        "POST",
        &format!("/api/accounts/codex/{second_id}/cli-command"),
        "{}",
    );
    assert_eq!(status, 200, "{second_prepared}");
    assert_ne!(second_prepared, prepared);
    let (_, list) = server.api("GET", "/api/accounts/codex", "");
    assert_eq!(list["active_account_id"], id);
    let instance_auth: Value =
        serde_json::from_reader(std::fs::File::open(instance.join("auth.json")).unwrap()).unwrap();
    assert_eq!(instance_auth["OPENAI_API_KEY"], api_key);
    let (status, result) = server.api(
        "POST",
        &format!("/api/accounts/codex/{second_id}/switch"),
        "{}",
    );
    assert_eq!(status, 200, "{result}");
    let (_, list) = server.api("GET", "/api/accounts/codex", "");
    assert_eq!(list["active_account_id"], second_id);
    assert!(!list.to_string().contains(api_key));
    assert!(!list.to_string().contains(second_key));

    std::fs::write(
        &auth_path,
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-unsaved-test-key"}"#,
    )
    .unwrap();
    let (_, list) = server.api("GET", "/api/accounts/codex", "");
    assert_eq!(list["active_account_id"], Value::Null);

    let cursor = json!({"email": "cursor@example.test", "access_token": "cursor-test-secret", "membership_type": "pro"});
    let (status, result) = server.api("POST", "/api/accounts/cursor/import", &cursor.to_string());
    assert_eq!(status, 200, "{result}");
    let (_, list) = server.api("GET", "/api/accounts/cursor", "");
    assert_eq!(list["accounts"][0]["email"], "cursor@example.test");
    assert!(!list.to_string().contains("cursor-test-secret"));

    let copilot = json!({"id": "copilot test", "github_login": "octocat", "github_id": 1, "github_access_token": "github-test-secret", "copilot_token": "copilot-test-secret", "created_at": 1, "last_used": 1,
        "copilot_quota_snapshots": { "premium_models": { "percent_remaining": 75.0 } }});
    let (status, result) = server.api("POST", "/api/accounts/copilot/import", &copilot.to_string());
    assert_eq!(status, 200, "{result}");
    let (_, list) = server.api("GET", "/api/accounts/copilot", "");
    assert_eq!(list["accounts"][0]["email"], "octocat");
    assert_eq!(list["accounts"][0]["quotas"][0]["remaining_percent"], 75.0);
    assert_eq!(list["active_account_id"], Value::Null);
    assert!(!list.to_string().contains("github-test-secret"));
    assert!(!list.to_string().contains("copilot-test-secret"));
    assert_eq!(
        server
            .api("POST", "/api/accounts/copilot/copilot%20test/switch", "{}")
            .0,
        409
    );
}

fn gateway_request(port: u16, method: &str, path: &str, key: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {key}\r\nCookie: private-browser-cookie\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let (mut rest, mut result) = (body, String::new());
        loop {
            let (size, data) = rest.split_once("\r\n").unwrap();
            let size = usize::from_str_radix(size.split(';').next().unwrap(), 16).unwrap();
            if size == 0 {
                break;
            }
            result.push_str(&data[..size]);
            rest = &data[size + 2..];
        }
        result
    } else {
        body.to_owned()
    };
    (status, body)
}

#[test]
fn manages_headless_pool_and_proxies_authenticated_requests_without_changing_profiles() {
    let mut server = TestServer::start();
    let (_, initial) = server.api("GET", "/api/api-service", "");
    assert_eq!(initial["running"], false);
    assert_eq!(server.api("POST", "/api/api-service/start", "{}").0, 409);
    assert_eq!(
        server
            .request("GET", "/api/api-service/connection", &[], "")
            .0,
        401
    );
    let upstream = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let upstream_port = upstream.server_addr().to_ip().unwrap().port();
    let upstream_key = "sk-pool-fixture-upstream-secret";
    let (_, imported) = server.api(
        "POST",
        "/api/accounts/codex/import",
        &json!({
            "auth_mode": "apikey", "OPENAI_API_KEY": upstream_key,
            "api_base_url": format!("http://127.0.0.1:{upstream_port}/prefix/v1")
        })
        .to_string(),
    );
    assert_eq!(imported["imported"], 1, "{imported}");
    let (_, saved) = server.api("GET", "/api/accounts/codex", "");
    let id = saved["accounts"][0]["id"].as_str().unwrap();
    let (_, added) = server.api(
        "POST",
        "/api/api-service/accounts/add",
        &json!({"account_ids": [id, id, "missing-id", "../../arbitrary"]}).to_string(),
    );
    assert_eq!(
        added["added_account_ids"].as_array().unwrap().len(),
        1,
        "{added}"
    );
    assert_eq!(added["skipped_accounts"].as_array().unwrap().len(), 2);
    let (_, connection) = server.api("GET", "/api/api-service/connection", "");
    let service_key = connection["api_key"].as_str().unwrap().to_owned();
    assert_ne!(service_key, upstream_key);
    for _ in 0..2 {
        assert_eq!(server.api("POST", "/api/api-service/start", "{}").0, 200);
    }
    let (_, running) = server.api("GET", "/api/api-service", "");
    assert_eq!(running["running"], true);
    assert!(!running.to_string().contains(&service_key));
    assert!(!running.to_string().contains(upstream_key));
    let port = running["port"].as_u64().unwrap() as u16;
    #[cfg(unix)]
    {
        server.restart();
        let (_, restored) = server.api("GET", "/api/api-service", "");
        assert_eq!(restored["running"], true);
        assert_eq!(restored["port"], port);
        let (_, details) = server.api("GET", "/api/api-service/connection", "");
        assert_eq!(details["api_key"], service_key);
    }
    assert_eq!(gateway_request(port, "GET", "/v1/models", TOKEN, "").0, 401);
    let mock = std::thread::spawn(move || {
        for expected in [
            "/prefix/v1/models",
            "/prefix/v1/responses",
            "/prefix/v1/responses",
        ] {
            let mut request = upstream
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            assert_eq!(request.url(), expected);
            assert!(request
                .headers()
                .iter()
                .any(|h| h.field.equiv("Authorization")
                    && h.value.as_str() == format!("Bearer {upstream_key}")));
            assert!(!request.headers().iter().any(|h| h.field.equiv("Cookie")));
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let (status, content_type, response) = if body.contains("reject-model") {
                (
                    429,
                    "application/json",
                    format!("{{\"error\":\"{upstream_key}\"}}"),
                )
            } else if expected.ends_with("models") {
                (
                    200,
                    "application/json",
                    r#"{"object":"list","data":[{"id":"fixture-model"}]}"#.into(),
                )
            } else {
                assert!(body.contains("fixture-model"));
                (200, "text/event-stream", "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_fixture\"}}\n\ndata: [DONE]\n\n".into())
            };
            request
                .respond(
                    tiny_http::Response::from_string(response)
                        .with_status_code(status)
                        .with_header(
                            tiny_http::Header::from_bytes("Content-Type", content_type).unwrap(),
                        ),
                )
                .unwrap();
        }
    });
    let (status, models) = gateway_request(port, "GET", "/v1/models", &service_key, "");
    assert_eq!(status, 200, "{models}");
    assert!(models.contains("fixture-model"));
    let (status, streamed) = gateway_request(
        port,
        "POST",
        "/v1/responses",
        &service_key,
        r#"{"model":"fixture-model","input":"hello","stream":true}"#,
    );
    assert_eq!(status, 200, "{streamed}");
    assert!(streamed.contains("resp_fixture") && streamed.contains("[DONE]"));
    let (status, rejected) = gateway_request(
        port,
        "POST",
        "/v1/responses",
        &service_key,
        r#"{"model":"reject-model","input":"hello"}"#,
    );
    assert_eq!(status, 429);
    assert!(!rejected.contains(upstream_key));
    mock.join().unwrap();
    assert!(!server
        ._profile
        .path()
        .join(CODEX_PROFILE)
        .join("auth.json")
        .exists());
    let (_, removed) = server.api(
        "POST",
        "/api/api-service/accounts/remove",
        &json!({"account_ids": [id]}).to_string(),
    );
    assert_eq!(removed["removed_account_ids"], json!([id]));
    let (_, saved) = server.api("GET", "/api/accounts/codex", "");
    assert_eq!(saved["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(
        gateway_request(port, "GET", "/v1/models", &service_key, "").0,
        503
    );
    for _ in 0..2 {
        assert_eq!(server.api("POST", "/api/api-service/stop", "{}").0, 200);
    }
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    let config: Value = serde_json::from_slice(
        &std::fs::read(server._profile.path().join("headless_api_service.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["enabled"], false);
    assert_eq!(config["account_ids"], json!([]));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(server._profile.path().join("headless_api_service.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn reports_occupied_ports_and_restores_enabled_service_on_startup() {
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = occupied.local_addr().unwrap().port();
    let server = TestServer::start_with(|_, root| {
        std::fs::write(root.join("headless_api_service.json"), json!({
            "enabled": true, "port": port, "api_key": "sk-service-test-only-persistent-key-1234567890",
            "account_ids": ["saved-account-no-longer-exists"]
        }).to_string()).unwrap();
    });
    let (_, status) = server.api("GET", "/api/api-service", "");
    assert_eq!(status["enabled"], true);
    assert_eq!(status["running"], false);
    assert!(status["error"].as_str().unwrap().contains("bind"));
    assert_eq!(status["accounts"][0]["member"], true);
    assert_eq!(status["accounts"][0]["eligible"], false);
    assert_eq!(server.api("POST", "/api/api-service/start", "{}").0, 409);
    drop(occupied);
    assert_eq!(server.api("POST", "/api/api-service/start", "{}").0, 200);
    let (_, status) = server.api("GET", "/api/api-service", "");
    assert_eq!(status["running"], true);
    assert_eq!(status["error"], Value::Null);
    assert_eq!(server.api("POST", "/api/api-service/stop", "{}").0, 200);
}

#[test]
fn refresh_all_handles_empty_accounts_and_ignores_current_platform_filters() {
    let server = TestServer::start();
    let (_, empty) = server.api("POST", "/api/accounts/refresh-all", "{}");
    assert_eq!(empty["total"], 0);
    assert_eq!(empty["running"], false);
    for key in [
        "sk-refresh-all-fixture-key-one",
        "sk-refresh-all-fixture-key-two",
    ] {
        assert_eq!(
            server
                .api(
                    "POST",
                    "/api/accounts/codex/import",
                    &json!({"auth_mode": "apikey", "OPENAI_API_KEY": key}).to_string()
                )
                .0,
            200
        );
    }
    let (status, job) = server.api("POST", "/api/accounts/refresh-all", "{}");
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["total"], 2);
    let mut completed = Value::Null;
    for _ in 0..100 {
        let (status, progress) = server.api("GET", "/api/accounts/refresh-all", "");
        assert_eq!(status, 200);
        if progress["running"] == false {
            completed = progress;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(completed["completed"], 2, "{completed}");
    assert_eq!(completed["results"].as_array().unwrap().len(), 2);
    assert!(completed["results"]
        .as_array()
        .unwrap()
        .iter()
        .all(|v| v["platform"] == "codex"));
    assert!(!completed.to_string().contains("sk-refresh-all"));
    assert_eq!(
        server
            .request(
                "POST",
                "/api/accounts/refresh-all",
                &[("Content-Type", "application/json")],
                "{}"
            )
            .0,
        401
    );
}

#[cfg(unix)]
impl TestServer {
    fn restart(&mut self) {
        assert!(Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap()
            .success());
        assert!(self.child.wait().unwrap().success());
        self.child = Command::new(env!("CARGO_BIN_EXE_cockpit-cli"))
            .args(["serve", "--port", "0"])
            .env("COCKPIT_WEB_TOKEN", TOKEN)
            .env("COCKPIT_TOOLS_DATA_DIR", self._profile.path())
            .env("CODEX_HOME", self._profile.path().join(CODEX_PROFILE))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(self.child.stderr.take().unwrap());
        let mut address = String::new();
        stderr.read_line(&mut address).unwrap();
        self.port = address.trim().rsplit(':').next().unwrap().parse().unwrap();
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        });
    }
}

#[test]
fn refresh_all_includes_every_provider_and_preserves_data_on_partial_failure() {
    // Provider requests terminate at a local rejecting proxy; no credentials or
    // network traffic leave the host during this test.
    let proxy = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = proxy.server_addr().to_ip().unwrap().port();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopping = stop.clone();
    let worker = std::thread::spawn(move || {
        while !stopping.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(request) = proxy.recv_timeout(Duration::from_millis(50)).unwrap() {
                std::thread::sleep(Duration::from_millis(200));
                request.respond(tiny_http::Response::empty(502)).unwrap();
            }
        }
    });
    let server = TestServer::start_with(|command, _| {
        command
            .env("HTTPS_PROXY", format!("http://127.0.0.1:{port}"))
            .env("HTTP_PROXY", format!("http://127.0.0.1:{port}"))
            .env("ALL_PROXY", format!("http://127.0.0.1:{port}"))
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost");
    });
    let fixtures = [
        (
            "codex",
            json!({"auth_mode": "apikey", "OPENAI_API_KEY": "sk-all-provider-test-secret"}),
        ),
        (
            "cursor",
            json!({"email": "refresh@example.test", "access_token": "cursor-refresh-fixture"}),
        ),
        (
            "copilot",
            json!({"id": "refresh-copilot", "github_login": "fixture", "github_id": 1, "github_access_token": "github-refresh-fixture", "copilot_token": "copilot-refresh-fixture", "created_at": 1, "last_used": 1}),
        ),
    ];
    for (platform, fixture) in fixtures {
        let (status, response) = server.api(
            "POST",
            &format!("/api/accounts/{platform}/import"),
            &fixture.to_string(),
        );
        assert_eq!(status, 200, "{platform}: {response}");
    }
    let (_, started) = server.api("POST", "/api/accounts/refresh-all", "{}");
    assert_eq!(started["total"], 3);
    assert_eq!(server.api("POST", "/api/accounts/refresh-all", "{}").0, 409);
    let mut completed = Value::Null;
    for _ in 0..200 {
        let (_, progress) = server.api("GET", "/api/accounts/refresh-all", "");
        if progress["running"] == false {
            completed = progress;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    worker.join().unwrap();
    assert_eq!(completed["completed"], 3, "{completed}");
    let results = completed["results"].as_array().unwrap();
    for platform in ["codex", "cursor", "copilot"] {
        assert!(results.iter().any(|result| result["platform"] == platform));
        let (_, saved) = server.api("GET", &format!("/api/accounts/{platform}"), "");
        assert_eq!(saved["accounts"].as_array().unwrap().len(), 1);
    }
    assert!(results.iter().any(|r| r["success"] == true));
    assert!(results.iter().any(|r| r["success"] == false));
    assert!(results
        .iter()
        .any(|r| r["platform"] == "cursor" && r["success"] == false));
    assert!(results.iter().any(|r| r["platform"] == "codex"
        && r["note"]
            .as_str()
            .is_some_and(|note| note.contains("unavailable"))));
    assert!(!completed.to_string().contains("fixture"));
}

#[test]
fn routes_chat_completions_accounts_to_their_native_endpoint() {
    let server = TestServer::start();
    let upstream = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let upstream_port = upstream.server_addr().to_ip().unwrap().port();
    let (status, imported) = server.api(
        "POST",
        "/api/accounts/codex/import",
        &json!({
            "auth_mode": "apikey", "OPENAI_API_KEY": "sk-chat-fixture-key",
            "api_base_url": format!("http://127.0.0.1:{upstream_port}/prefix/v1/chat/completions")
        })
        .to_string(),
    );
    assert_eq!(status, 200, "{imported}");
    let (_, saved) = server.api("GET", "/api/accounts/codex", "");
    let id = saved["accounts"][0]["id"].as_str().unwrap();
    let (_, added) = server.api(
        "POST",
        "/api/api-service/accounts/add",
        &json!({"account_ids": [id]}).to_string(),
    );
    assert_eq!(added["added_account_ids"], json!([id]));
    assert_eq!(server.api("POST", "/api/api-service/start", "{}").0, 200);
    let (_, running) = server.api("GET", "/api/api-service", "");
    let port = running["port"].as_u64().unwrap() as u16;
    let (_, connection) = server.api("GET", "/api/api-service/connection", "");
    let key = connection["api_key"].as_str().unwrap();
    assert_eq!(
        gateway_request(
            port,
            "POST",
            "/v1/responses",
            key,
            r#"{"model":"fixture","input":"hello"}"#
        )
        .0,
        503
    );
    let mock = std::thread::spawn(move || {
        let mut request = upstream
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(request.url(), "/prefix/v1/chat/completions");
        let mut body = String::new();
        request.as_reader().read_to_string(&mut body).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["messages"][0]["content"],
            "hello"
        );
        request
            .respond(
                tiny_http::Response::from_string(
                    r#"{"id":"chat_fixture","object":"chat.completion","choices":[]}"#,
                )
                .with_header(
                    tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap(),
                ),
            )
            .unwrap();
    });
    let (status, response) = gateway_request(
        port,
        "POST",
        "/v1/chat/completions",
        key,
        r#"{"model":"fixture","messages":[{"role":"user","content":"hello"}]}"#,
    );
    assert_eq!(status, 200, "{response}");
    assert!(response.contains("chat_fixture"));
    mock.join().unwrap();
    assert_eq!(server.api("POST", "/api/api-service/stop", "{}").0, 200);
}

#[test]
fn configures_headless_api_lan_scope_and_port_while_stopped() {
    let mut server = TestServer::start_with(|_, root| {
        std::fs::write(root.join("headless_api_service.json"), json!({
            "enabled": false, "port": 0, "api_key": "sk-service-test-only-persistent-key-1234567890",
            "account_ids": ["missing-saved-account"]
        }).to_string()).unwrap();
    });
    let (_, initial) = server.api("GET", "/api/api-service", "");
    assert_eq!(initial["access_scope"], "localhost");
    assert_eq!(initial["bind_host"], "127.0.0.1");
    assert_eq!(
        server
            .request(
                "POST",
                "/api/api-service/config",
                &[],
                r#"{"access_scope":"lan","port":0}"#
            )
            .0,
        401
    );
    for invalid in [
        json!({"access_scope":"public","port":0}),
        json!({"access_scope":"lan","port":65536}),
        json!({"access_scope":"lan","port":-1}),
        json!({"access_scope":"lan","port":0,"extra":true}),
        json!({"access_scope":"lan"}),
    ] {
        assert_eq!(
            server
                .api("POST", "/api/api-service/config", &invalid.to_string())
                .0,
            400
        );
    }
    // A listener on another loopback IP must conflict with an all-interface bind.
    let occupied = std::net::TcpListener::bind("127.0.0.2:0").unwrap();
    let port = occupied.local_addr().unwrap().port();
    assert_eq!(
        server
            .api(
                "POST",
                "/api/api-service/config",
                &json!({"access_scope":"lan","port":port}).to_string()
            )
            .0,
        200
    );
    assert_eq!(server.api("POST", "/api/api-service/start", "{}").0, 409);
    drop(occupied);
    assert_eq!(server.api("POST", "/api/api-service/start", "{}").0, 200);
    let (_, running) = server.api("GET", "/api/api-service", "");
    assert_eq!(running["access_scope"], "lan");
    assert_eq!(running["bind_host"], "0.0.0.0");
    assert_eq!(running["port"], port);
    let mut remote = TcpStream::connect(("127.0.0.2", port)).unwrap();
    remote
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        remote,
        "GET /v1/models HTTP/1.1\r\nHost: 127.0.0.2:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    remote.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 401"), "{response}");
    assert_eq!(
        server
            .api(
                "POST",
                "/api/api-service/config",
                r#"{"access_scope":"localhost","port":0}"#
            )
            .0,
        409
    );
    #[cfg(unix)]
    {
        server.restart();
        let (_, restored) = server.api("GET", "/api/api-service", "");
        assert_eq!(restored["access_scope"], "lan");
        assert_eq!(restored["port"], port);
        assert_eq!(restored["running"], true);
    }
    assert_eq!(server.api("POST", "/api/api-service/stop", "{}").0, 200);
    assert_eq!(
        server
            .api(
                "POST",
                "/api/api-service/config",
                &json!({"access_scope":"localhost","port":port}).to_string()
            )
            .0,
        200
    );
    assert_eq!(server.api("POST", "/api/api-service/start", "{}").0, 200);
    assert!(TcpStream::connect(("127.0.0.2", port)).is_err());
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());
}

fn responses_gateway() -> (TestServer, tiny_http::Server, u16, String) {
    let server = TestServer::start();
    let upstream = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = upstream.server_addr().to_ip().unwrap().port();
    let (status, imported)=server.api("POST","/api/accounts/codex/import",&json!({"auth_mode":"apikey","OPENAI_API_KEY":"sk-responses-translation-fixture","api_wire_api":"responses","api_base_url":format!("http://127.0.0.1:{port}/v1")}).to_string());
    assert_eq!(status, 200, "{imported}");
    let (_, saved) = server.api("GET", "/api/accounts/codex", "");
    let id = saved["accounts"][0]["id"].as_str().unwrap();
    assert_eq!(
        server
            .api(
                "POST",
                "/api/api-service/accounts/add",
                &json!({"account_ids":[id]}).to_string()
            )
            .0,
        200
    );
    assert_eq!(server.api("POST", "/api/api-service/start", "{}").0, 200);
    let (_, running) = server.api("GET", "/api/api-service", "");
    let (_, connection) = server.api("GET", "/api/api-service/connection", "");
    (
        server,
        upstream,
        running["port"].as_u64().unwrap() as u16,
        connection["api_key"].as_str().unwrap().to_owned(),
    )
}

#[test]
fn translates_chat_text_tools_history_models_and_errors_through_responses() {
    let (server, upstream, port, key) = responses_gateway();
    let worker = std::thread::spawn(move || {
        for turn in 0..5 {
            let mut request = upstream
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let (status, content_type, response) = if turn == 0 {
                assert_eq!(request.url(), "/v1/models");
                (
                    200,
                    "application/json",
                    json!({"models":[{"slug":"fixture","base_instructions":"private metadata"}]})
                        .to_string(),
                )
            } else {
                assert_eq!(request.url(), "/v1/responses");
                let payload: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(payload["stream"], true);
                assert!(payload.get("messages").is_none());
                assert_eq!(payload["max_output_tokens"], 50);
                if turn == 4 {
                    (
                        429,
                        "application/json",
                        r#"{"error":"sk-responses-translation-fixture"}"#.into(),
                    )
                } else {
                    let output = if turn == 2 {
                        assert_eq!(payload["tools"][0]["name"], "clock");
                        assert_eq!(
                            payload["tool_choice"],
                            json!({"type":"function","name":"clock"})
                        );
                        json!([{"type":"function_call","call_id":"clock_1","name":"clock","arguments":"{}"}])
                    } else {
                        if turn == 3 {
                            assert_eq!(payload["input"][1]["type"], "function_call");
                            assert_eq!(
                                payload["input"][2],
                                json!({"type":"function_call_output","call_id":"clock_1","output":"12:00"})
                            );
                        }
                        json!([{"type":"message","content":[{"type":"output_text","text":"Xin chào"}]}])
                    };
                    let response = json!({"id":"resp_mock","model":"fixture","status":"completed","output":output,"usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}});
                    let data = format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        json!({"type":"response.completed","response":response})
                    );
                    (200, "text/event-stream", data)
                }
            };
            request
                .respond(
                    tiny_http::Response::from_string(response)
                        .with_status_code(status)
                        .with_header(
                            tiny_http::Header::from_bytes("Content-Type", content_type).unwrap(),
                        ),
                )
                .unwrap();
        }
    });
    let (status, models) = gateway_request(port, "GET", "/v1/models", &key, "");
    assert_eq!(status, 200);
    let models: Value = serde_json::from_str(&models).unwrap();
    assert_eq!(models["data"][0]["id"], "fixture");
    assert!(!models.to_string().contains("private metadata"));
    let mut chat = json!({"model":"fixture","messages":[{"role":"user","content":"hello"}],"max_tokens":50,"stream":true,"stream_options":{"include_usage":true}});
    let (status, text) = gateway_request(
        port,
        "POST",
        "/v1/chat/completions",
        &key,
        &chat.to_string(),
    );
    assert_eq!(status, 200);
    assert!(text.contains("Xin chào") && text.contains("[DONE]") && text.contains("prompt_tokens"));
    chat["stream"] = json!(false);
    chat["tools"] = json!([{"type":"function","function":{"name":"clock","parameters":{"type":"object","properties":{}}}}]);
    chat["tool_choice"] = json!({"type":"function","function":{"name":"clock"}});
    let (status, tool) = gateway_request(
        port,
        "POST",
        "/v1/chat/completions",
        &key,
        &chat.to_string(),
    );
    assert_eq!(status, 200);
    let tool: Value = serde_json::from_str(&tool).unwrap();
    assert_eq!(tool["choices"][0]["finish_reason"], "tool_calls");
    chat["messages"].as_array_mut().unwrap().extend([
        tool["choices"][0]["message"].clone(),
        json!({"role":"tool","tool_call_id":"clock_1","content":"12:00"}),
    ]);
    chat["stream"] = json!(true);
    let (status, followup) = gateway_request(
        port,
        "POST",
        "/v1/chat/completions",
        &key,
        &chat.to_string(),
    );
    assert_eq!(status, 200);
    assert!(followup.contains("Xin chào"));
    let (status, error) = gateway_request(
        port,
        "POST",
        "/v1/chat/completions",
        &key,
        &chat.to_string(),
    );
    assert_eq!(status, 429);
    assert!(!error.contains("sk-responses-translation-fixture"));
    chat["n"] = json!(2);
    assert_eq!(
        gateway_request(
            port,
            "POST",
            "/v1/chat/completions",
            &key,
            &chat.to_string()
        )
        .0,
        400
    );
    worker.join().unwrap();
    assert_eq!(server.api("POST", "/api/api-service/stop", "{}").0, 200);
}

#[test]
fn rejects_incomplete_translated_nonstream_response() {
    let (_server, upstream, port, key) = responses_gateway();
    let worker = std::thread::spawn(move || {
        let request = upstream
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        request
            .respond(
                tiny_http::Response::from_string(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
                )
                .with_header(
                    tiny_http::Header::from_bytes("Content-Type", "text/event-stream").unwrap(),
                ),
            )
            .unwrap();
    });
    let (status, body) = gateway_request(
        port,
        "POST",
        "/v1/chat/completions",
        &key,
        r#"{"model":"fixture","messages":[{"role":"user","content":"hello"}]}"#,
    );
    assert_eq!(status, 502);
    assert!(!body.contains("partial"));
    worker.join().unwrap();
}

#[test]
fn prefers_native_chat_accounts_over_responses_fallback() {
    let (server, fallback, port, key) = responses_gateway();
    let native = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let native_port = native.server_addr().to_ip().unwrap().port();
    assert_eq!(server.api("POST","/api/accounts/codex/import",&json!({"auth_mode":"apikey","OPENAI_API_KEY":"sk-native-priority-fixture","api_wire_api":"chat_completions","api_base_url":format!("http://127.0.0.1:{native_port}/v1/chat/completions")}).to_string()).0,200);
    let (_, saved) = server.api("GET", "/api/accounts/codex", "");
    let ids: Vec<_> = saved["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].clone())
        .collect();
    server.api(
        "POST",
        "/api/api-service/accounts/add",
        &json!({"account_ids":ids}).to_string(),
    );
    let worker = std::thread::spawn(move || {
        for _ in 0..2 {
            let request = native
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            assert_eq!(request.url(), "/v1/chat/completions");
            request
                .respond(
                    tiny_http::Response::from_string(r#"{"id":"native","choices":[]}"#)
                        .with_header(
                            tiny_http::Header::from_bytes("Content-Type", "application/json")
                                .unwrap(),
                        ),
                )
                .unwrap();
        }
    });
    for _ in 0..2 {
        let (status, body) = gateway_request(
            port,
            "POST",
            "/v1/chat/completions",
            &key,
            r#"{"model":"fixture","messages":[{"role":"user","content":"hello"}]}"#,
        );
        assert_eq!(status, 200);
        assert!(body.contains("native"));
    }
    worker.join().unwrap();
    assert!(fallback
        .recv_timeout(Duration::from_millis(50))
        .unwrap()
        .is_none());
}

#[test]
fn stopping_gateway_cancels_translated_stream_without_success_marker() {
    let server = TestServer::start();
    let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    server.api("POST","/api/accounts/codex/import",&json!({"auth_mode":"apikey","OPENAI_API_KEY":"sk-cancel-fixture","api_wire_api":"responses","api_base_url":format!("http://127.0.0.1:{upstream_port}/v1")}).to_string());
    let (_, saved) = server.api("GET", "/api/accounts/codex", "");
    server.api(
        "POST",
        "/api/api-service/accounts/add",
        &json!({"account_ids":[saved["accounts"][0]["id"]]}).to_string(),
    );
    server.api("POST", "/api/api-service/start", "{}");
    let (_, running) = server.api("GET", "/api/api-service", "");
    let (_, connection) = server.api("GET", "/api/api-service/connection", "");
    let port = running["port"].as_u64().unwrap() as u16;
    let key = connection["api_key"].as_str().unwrap().to_owned();
    let (release, wait) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let (mut socket, _) = upstream.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut payload = vec![0; length];
        reader.read_exact(&mut payload).unwrap();
        let data = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n";
        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",data.len(),data).unwrap();
        socket.flush().unwrap();
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let (seen, ready) = std::sync::mpsc::channel();
    let client = std::thread::spawn(move || {
        let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let body =
            r#"{"model":"fixture","stream":true,"messages":[{"role":"user","content":"hello"}]}"#;
        write!(socket,"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
        let mut all = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let n = socket.read(&mut buffer).unwrap();
            assert_ne!(n, 0);
            all.extend_from_slice(&buffer[..n]);
            if String::from_utf8_lossy(&all).contains("partial") {
                break;
            }
        }
        seen.send(()).unwrap();
        socket.read_to_end(&mut all).unwrap();
        assert!(!String::from_utf8_lossy(&all).contains("[DONE]"));
    });
    ready.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(server.api("POST", "/api/api-service/stop", "{}").0, 200);
    client.join().unwrap();
    release.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn moves_accounts_to_an_encrypted_bin_and_restores_them_without_overwriting_live_accounts() {
    let server = TestServer::start();
    for (platform, account, secret) in [
        ("codex", json!({"auth_mode":"apikey", "OPENAI_API_KEY":"sk-bin-test-secret"}), "sk-bin-test-secret"),
        ("cursor", json!({"id":"cursor-bin-test", "email":"bin@cursor.test", "access_token":"cursor-bin-secret", "created_at":1,"last_used":1}), "cursor-bin-secret"),
        ("copilot", json!({"id":"copilot bin test", "github_login":"bin-user", "github_id":123,"github_access_token":"gho_bin_secret", "copilot_token":"copilot-bin-secret", "created_at":1,"last_used":1}), "gho_bin_secret"),
    ] {
        let base = format!("/api/accounts/{platform}");
        let (status, result) = server.api("POST", &format!("{base}/import"), &account.to_string());
        assert_eq!(status, 200, "{platform}: {result}");
        let (_, before) = server.api("GET", &base, "");
        let account_id = before["accounts"][0]["id"].as_str().unwrap();
        let endpoint = format!("{base}/{}/bin", urlencoding::encode(account_id));
        if platform == "codex" {
            assert_eq!(server.api("POST", "/api/api-service/accounts/add", &json!({"account_ids":[account_id]}).to_string()).0, 200);
            let (_, service) = server.api("GET", "/api/api-service", "");
            assert_eq!(service["member_count"], 1);
        }
        assert_eq!(server.request("POST", &endpoint, &[], "{}").0, 401);
        assert_eq!(server.api("GET", &endpoint, "").0, 405);
        let (status, result) = server.api("POST", &endpoint, "{}");
        assert_eq!(status, 200, "{platform}: {result}");
        if platform == "codex" {
            let (_, service) = server.api("GET", "/api/api-service", "");
            assert_eq!(service["member_count"], 0);
        }
        let (_, after) = server.api("GET", &base, "");
        assert_eq!(after["accounts"].as_array().unwrap().len(), 0);
        let (_, bin) = server.api("GET", &format!("{base}/bin"), "");
        assert_eq!(bin["accounts"].as_array().unwrap().len(), 1);
        assert!(!bin.to_string().contains(secret));
        let entry_id = bin["accounts"][0]["id"].as_str().unwrap();
        let kind = if platform == "copilot" { "github_copilot" } else { platform };
        let snapshot = server._profile.path().join(format!("headless_{kind}_account_recycle_bin/{entry_id}.json"));
        let stored = std::fs::read_to_string(&snapshot).unwrap();
        assert!(stored.contains("ciphertext"));
        assert!(!stored.contains(secret));
        assert_eq!(server.api("POST", &endpoint, "{}").0, 404);
        let restore = format!("{base}/bin/{entry_id}/restore");
        let (status, result) = server.api("POST", &restore, "{}");
        assert_eq!(status, 200, "{platform}: {result}");
        let (_, restored) = server.api("GET", &base, "");
        assert_eq!(restored["accounts"][0]["id"], account_id);
        assert!(!snapshot.exists());
        assert_eq!(server.api("POST", &endpoint, "{}").0, 200);
        let (_, bin) = server.api("GET", &format!("{base}/bin"), "");
        let entry_id = bin["accounts"][0]["id"].as_str().unwrap();
        assert_eq!(server.api("POST", &format!("{base}/import"), &account.to_string()).0, 200);
        assert_eq!(server.api("POST", &format!("{base}/bin/{entry_id}/restore"), "{}").0, 400);
        let (_, kept) = server.api("GET", &format!("{base}/bin"), "");
        assert_eq!(kept["accounts"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn bin_write_failure_keeps_the_saved_account() {
    let server = TestServer::start();
    assert_eq!(server.api("POST", "/api/accounts/codex/import", &json!({
        "auth_mode":"apikey", "OPENAI_API_KEY":"sk-bin-write-failure"
    }).to_string()).0, 200);
    let (_, before) = server.api("GET", "/api/accounts/codex", "");
    let id = before["accounts"][0]["id"].as_str().unwrap();
    let bin = server._profile.path().join("headless_codex_account_recycle_bin");
    std::fs::write(&bin, "block directory creation").unwrap();
    assert_eq!(server.api("POST", &format!("/api/accounts/codex/{id}/bin"), "{}").0, 400);
    let (_, after) = server.api("GET", "/api/accounts/codex", "");
    assert_eq!(after["accounts"][0]["id"], id);
}

#[test]
fn codex_device_login_requires_authentication_and_a_matching_login_id() {
    let server = TestServer::start();
    for action in ["start", "poll", "cancel"] {
        let path = format!("/api/accounts/codex/login/{action}");
        let (status, _, _) =
            server.request("POST", &path, &[("Content-Type", "application/json")], "{}");
        assert_eq!(status, 401);
        if action != "start" {
            assert_eq!(server.api("POST", &path, "{}").0, 400);
            let (status, body) = server.api("POST", &path, r#"{"login_id":"unknown"}"#);
            assert_eq!(status, 404);
            assert!(!body.to_string().contains("access_token"));
        }
    }
}
