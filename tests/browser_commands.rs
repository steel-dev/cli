use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const ID: &str = "4f7c2b1e-9a3d-4e5f-8b6a-1c2d3e4f5a6b";

struct Cli {
    config: TempDir,
    api: String,
}

impl Cli {
    fn new(server: &MockServer) -> Self {
        Self {
            config: tempfile::tempdir().unwrap(),
            api: format!("{}/v1", server.uri()),
        }
    }

    fn command(&self, dir: &Path, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_steel"));
        command
            .current_dir(dir)
            .env("STEEL_CONFIG_DIR", self.config.path())
            .env("STEEL_API_URL", &self.api)
            .env("STEEL_API_KEY", "sk-test")
            .env("STEEL_TELEMETRY_DISABLED", "1")
            .arg("--no-update-check")
            .arg("--json")
            .args(args);
        command
    }

    async fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(dir, args).output().await.unwrap()
    }

    fn spawn(&self, args: &[&str]) -> tokio::process::Child {
        self.command(self.config.path(), args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    async fn run(&self, args: &[&str]) -> Output {
        self.run_in(self.config.path(), args).await
    }

    fn state_path(&self, name: &str) -> PathBuf {
        self.config
            .path()
            .join("browser-sessions")
            .join(format!("{name}.json"))
    }

    fn state(&self, name: &str) -> Option<Value> {
        let text = std::fs::read_to_string(self.state_path(name)).ok()?;
        Some(serde_json::from_str(&text).unwrap())
    }

    fn write_state(&self, name: &str) {
        self.write_session(name, ID);
    }

    fn write_session(&self, name: &str, id: &str) {
        let dir = self.config.path().join("browser-sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let state = json!({"name": name, "id": id, "mode": "cloud", "apiUrl": self.api});
        std::fs::write(dir.join(format!("{name}.json")), state.to_string()).unwrap();
    }
}

fn json_out(output: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|_| {
        panic!(
            "expected JSON, got stdout={stdout} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn session_json() -> Value {
    json!({
        "id": ID,
        "status": "live",
        "createdAt": "2026-10-30T00:00:00.000Z",
        "timeout": 3_600_000,
        "inactivityTimeout": 600_000,
        "websocketUrl": format!("wss://connect.steel.dev?sessionId={ID}"),
        "sessionViewerUrl": format!("https://app.steel.dev/sessions/{ID}")
    })
}

fn completed(next: &str, results: Value) -> Value {
    json!({
        "next": next,
        "epoch": 1,
        "page": {"tab": "t1", "url": "https://example.com/", "title": "Example"},
        "execution": {"id": "x-1", "state": "completed", "effect": "applied", "replayed": false, "ran": 1},
        "results": results,
        "events": {"cursor": "c-4", "items": []}
    })
}

fn commands_path() -> String {
    format!("/v1/sessions/{ID}/commands")
}

async fn command_bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path() == commands_path())
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

#[tokio::test]
async fn start_act_and_stop_without_a_daemon() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/sessions"))
        .and(body_partial_json(
            json!({"timeout": 900_000, "inactivityTimeout": 600_000}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(session_json()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .and(body_partial_json(
            json!({"commands": [{"command": "click"}]}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(
            "op_1",
            json!([{"ok": true, "effect": "applied"}]),
        )))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .and(body_partial_json(json!({"commands": [{"command": "snapshot"}]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(
            "op_2",
            json!([{"ok": true, "effect": "none", "snapshotId": "s-1", "snapshot": "- button \"Save\" [ref=e5]"}]),
        )))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/sessions/{ID}/release")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success": true})))
        .expect(1)
        .mount(&server)
        .await;

    let cli = Cli::new(&server);

    let started = cli.run(&["browser", "start", "--session", "work"]).await;
    assert!(started.status.success(), "{started:?}");
    let out = json_out(&started);
    assert_eq!(out["data"]["id"], ID);
    assert_eq!(out["data"]["name"], "work");
    assert!(out["data"].get("replacedSessionId").is_none());
    assert_eq!(cli.state("work").unwrap()["id"], ID);

    let clicked = cli
        .run(&["browser", "click", "e5", "--session", "work"])
        .await;
    assert!(clicked.status.success(), "{clicked:?}");
    let state = cli.state("work").unwrap();
    assert_eq!(state["next"], "op_1");
    assert_eq!(state["tab"], "t1");
    assert!(state.get("events").is_none());

    let snap = cli
        .run(&["browser", "snapshot", "-i", "--session", "work"])
        .await;
    assert!(snap.status.success(), "{snap:?}");
    let out = json_out(&snap);
    assert_eq!(
        out["data"]["results"][0]["snapshot"],
        "- button \"Save\" [ref=e5]"
    );
    let state = cli.state("work").unwrap();
    assert_eq!(state["snapshot"]["id"], "s-1");
    assert_eq!(state["snapshot"]["interactive"], true);

    let bodies = command_bodies(&server).await;
    assert_eq!(
        bodies[0],
        json!({"commands": [{"command": "click", "target": "e5"}]})
    );
    assert_eq!(
        bodies[1],
        json!({
            "after": "op_1",
            "commands": [{"command": "snapshot", "interactive": true, "tab": "t1"}]
        })
    );
    let keys: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path() == commands_path())
        .map(|r| r.headers.get("idempotency-key").cloned())
        .collect();
    assert!(keys.iter().all(Option::is_some));
    assert_ne!(keys[0], keys[1]);

    let stopped = cli.run(&["browser", "stop", "--session", "work"]).await;
    assert!(stopped.status.success(), "{stopped:?}");
    assert!(cli.state("work").is_none());
}

#[tokio::test]
async fn status_and_cancel_use_the_execution_routes() {
    let server = MockServer::start().await;
    let execution = |state: &str| {
        json!({
            "page": null,
            "execution": {"id": "x-7", "state": state, "effect": "none", "replayed": false, "ran": 1},
            "results": []
        })
    };
    Mock::given(method("GET"))
        .and(path(format!("/v1/sessions/{ID}/commands/executions/x-7")))
        .respond_with(ResponseTemplate::new(200).set_body_json(execution("completed")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/v1/sessions/{ID}/commands/executions/x-7/cancel"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(execution("cancelled")))
        .expect(1)
        .mount(&server)
        .await;

    let cli = Cli::new(&server);
    cli.write_state("work");

    let status = cli
        .run(&["browser", "status", "x-7", "--session", "work"])
        .await;
    assert!(status.status.success(), "{status:?}");
    assert_eq!(json_out(&status)["data"]["execution"]["state"], "completed");

    let cancel = cli
        .run(&["browser", "cancel", "x-7", "--session", "work"])
        .await;
    assert!(cancel.status.success(), "{cancel:?}");
    assert_eq!(json_out(&cancel)["data"]["execution"]["state"], "cancelled");
    assert!(command_bodies(&server).await.is_empty());
}

fn execution_reply(state: &str, results: Value) -> Value {
    json!({
        "next": "op_2",
        "page": null,
        "execution": {"id": "x-9", "state": state, "effect": "none", "replayed": false, "ran": 1},
        "results": results
    })
}

async fn mount_cancel(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path(format!(
            "/v1/sessions/{ID}/commands/executions/x-9/cancel"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(execution_reply(
            "cancelled",
            json!([{"command": "wait", "ok": false, "effect": "none", "error": {
                "code": "cancelled",
                "message": "The execution was cancelled."
            }}]),
        )))
        .expect(1)
        .mount(server)
        .await;
}

#[cfg(unix)]
const WAIT_FOR_TEXT: &[&str] = &[
    "browser",
    "wait",
    "--text",
    "Done",
    "--timeout",
    "50000",
    "--session",
    "work",
];

#[cfg(unix)]
async fn interrupt_once_sent(cli: &Cli, server: &MockServer, route: &str, args: &[&str]) -> Output {
    let child = cli.spawn(args);
    for _ in 0..250 {
        let requests = server.received_requests().await.unwrap();
        if requests.iter().any(|r| r.url.path() == route) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let pid = child.id().unwrap().to_string();
    let sent = std::process::Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .unwrap();
    assert!(sent.success());
    child.wait_with_output().await.unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_cancels_a_command_once_its_execution_id_arrives() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(1500))
                .set_body_json(execution_reply("running", json!([]))),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/v1/sessions/{ID}/commands/executions/x-9")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(execution_reply("running", json!([]))),
        )
        .expect(0)
        .mount(&server)
        .await;
    mount_cancel(&server).await;
    let cli = Cli::new(&server);
    cli.write_state("work");

    let out = interrupt_once_sent(&cli, &server, &commands_path(), WAIT_FOR_TEXT).await;
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    assert_eq!(json_out(&out)["error_code"], "cancelled");
}

#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_while_waiting_to_retry_a_busy_command_does_not_send_it() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "5")
                .set_body_json(json!({"error": {
                    "code": "queue_full",
                    "message": "Too many executions are waiting in this session."
                }})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/v1/sessions/{ID}/commands/executions/x-9/cancel"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(execution_reply("cancelled", json!([]))),
        )
        .expect(0)
        .mount(&server)
        .await;
    let cli = Cli::new(&server);
    cli.write_state("work");

    let out = interrupt_once_sent(&cli, &server, &commands_path(), WAIT_FOR_TEXT).await;
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    let body = json_out(&out);
    assert_eq!(body["error_code"], "interrupted");
    assert_eq!(body["error"], "Stopped. The command did not start.");
}

#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_exits_130_even_when_the_cancel_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(1500))
                .set_body_json(execution_reply("running", json!([]))),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/v1/sessions/{ID}/commands/executions/x-9/cancel"
        )))
        .respond_with(ResponseTemplate::new(410).set_body_json(json!({"error": {
            "code": "session_ended",
            "message": "The session has ended."
        }})))
        .expect(1)
        .mount(&server)
        .await;
    let cli = Cli::new(&server);
    cli.write_state("work");

    let out = interrupt_once_sent(&cli, &server, &commands_path(), WAIT_FOR_TEXT).await;
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    assert_eq!(json_out(&out)["error_code"], "session_ended");
}

#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_while_saving_a_download_keeps_the_session_state() {
    let server = MockServer::start().await;
    let route = format!("/v1/sessions/{ID}/files/report.csv");
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(
            "op_7",
            json!([{"command": "wait", "ok": true, "effect": "none", "file": "report.csv"}]),
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(route.clone()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_bytes(b"a,b\n".to_vec()),
        )
        .mount(&server)
        .await;
    let cli = Cli::new(&server);
    cli.write_state("work");

    let out = interrupt_once_sent(
        &cli,
        &server,
        &route,
        &["browser", "wait", "--download", "--session", "work"],
    )
    .await;
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    assert_eq!(json_out(&out)["error_code"], "interrupted");
    assert_eq!(cli.state("work").unwrap()["next"], "op_7");
    assert!(!cli.config.path().join("report.csv").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_cancels_a_command_while_waiting_for_it() {
    let server = MockServer::start().await;
    let route = format!("/v1/sessions/{ID}/commands/executions/x-9");
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(execution_reply("running", json!([]))),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(route.clone()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(execution_reply("running", json!([]))),
        )
        .mount(&server)
        .await;
    mount_cancel(&server).await;
    let cli = Cli::new(&server);
    cli.write_state("work");

    let out = interrupt_once_sent(&cli, &server, &route, WAIT_FOR_TEXT).await;
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    assert_eq!(json_out(&out)["error_code"], "cancelled");
    assert_eq!(cli.state("work").unwrap()["next"], "op_2");
}

#[tokio::test]
async fn diff_observes_against_the_last_snapshot() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(|_: &Request| {
            let mut body = completed("op_3", json!([{"ok": true, "effect": "applied"}]));
            body["observe"] = json!({"snapshotId": "s-8", "base": "s-7", "diff": "-  - button \"Save\"\n+  - button \"Saved\"", "full": false});
            ResponseTemplate::new(200).set_body_json(body)
        })
        .mount(&server)
        .await;
    let cli = Cli::new(&server);
    let dir = cli.config.path().join("browser-sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let state = json!({
        "name": "s", "id": ID, "mode": "cloud", "apiUrl": cli.api,
        "snapshot": {"id": "s-7", "interactive": true, "compact": false}
    });
    std::fs::write(dir.join("s.json"), state.to_string()).unwrap();

    let out = cli
        .run(&["browser", "click", "e5", "--diff", "--session", "s"])
        .await;
    assert!(out.status.success(), "{out:?}");
    let body = &command_bodies(&server).await[0];
    assert_eq!(
        body["observe"],
        json!({"mode": "diff", "base": "s-7", "interactive": true})
    );
    let state = cli.state("s").unwrap();
    assert_eq!(state["snapshot"]["id"], "s-8");
    assert_eq!(state["snapshot"]["interactive"], true);
}

#[tokio::test]
async fn an_ended_session_clears_its_state() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(ResponseTemplate::new(410).set_body_json(json!({
            "error": {"code": "session_ended", "message": "Session has ended."}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let cli = Cli::new(&server);
    cli.write_state("gone");

    let out = cli
        .run(&["browser", "click", "e1", "--session", "gone"])
        .await;
    assert!(!out.status.success());
    let out = json_out(&out);
    assert_eq!(out["success"], false);
    assert_eq!(out["error_code"], "session_ended");
    assert!(
        out["error"]
            .as_str()
            .unwrap()
            .contains("steel browser start --session gone")
    );
    assert!(cli.state("gone").is_none());
}

#[tokio::test]
async fn a_failed_command_exits_non_zero_with_the_engine_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "next": "op_5",
            "epoch": 1,
            "page": {"tab": "t1", "url": "https://example.com/", "title": "Example"},
            "execution": {"id": "x-2", "state": "failed", "effect": "none", "replayed": false, "ran": 1},
            "results": [{"ok": false, "effect": "none", "error": {"code": "stale_ref", "message": "Ref e9 is not known. Take a new snapshot.", "reason": "unknown"}}]
        })))
        .mount(&server)
        .await;
    let cli = Cli::new(&server);
    cli.write_state("s");

    let out = cli.run(&["browser", "click", "e9", "--session", "s"]).await;
    assert_eq!(out.status.code(), Some(1));
    let out = json_out(&out);
    assert_eq!(out["success"], false);
    assert_eq!(out["error_code"], "stale_ref");
    assert_eq!(out["data"]["execution"]["id"], "x-2");
    assert_eq!(cli.state("s").unwrap()["next"], "op_5");
}

#[tokio::test]
async fn a_session_id_attaches_without_a_local_start() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/v1/sessions/{ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(session_json()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(
            "op_1",
            json!([{"ok": true, "effect": "none", "value": "Example"}]),
        )))
        .mount(&server)
        .await;
    let cli = Cli::new(&server);

    let out = cli.run(&["browser", "get", "title", "--session", ID]).await;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(json_out(&out)["data"]["results"][0]["value"], "Example");
    assert_eq!(cli.state(ID).unwrap()["id"], ID);
}

#[tokio::test]
async fn stop_all_forgets_attached_sessions_without_stopping_them() {
    const OWN: &str = "9b1c2d3e-4f5a-4b6c-8d7e-0f1a2b3c4d5e";
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/v1/sessions/{ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(session_json()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(
            "op_1",
            json!([{"ok": true, "effect": "none", "value": "Example"}]),
        )))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/sessions/{OWN}/release")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success": true})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/sessions/{ID}/release")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success": true})))
        .expect(0)
        .mount(&server)
        .await;
    let cli = Cli::new(&server);

    let attached = cli.run(&["browser", "get", "title", "--session", ID]).await;
    assert!(attached.status.success(), "{attached:?}");
    assert_eq!(cli.state(ID).unwrap()["attached"], true);
    cli.write_session("own", OWN);

    let out = cli.run(&["browser", "stop", "--all"]).await;
    assert!(out.status.success(), "{out:?}");
    let data = &json_out(&out)["data"];
    assert_eq!(data["stoppedSessions"], json!(["own"]));
    assert_eq!(data["detachedSessions"], json!([ID]));
    assert!(cli.state("own").is_none());
    assert!(cli.state(ID).is_none());
}

const NEW_ID: &str = "0d6e7f80-91a2-4b3c-8d4e-5f60718293a4";

async fn start_replacing_work(release: ResponseTemplate) -> Output {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/sessions/{ID}/release")))
        .respond_with(release)
        .expect(1)
        .mount(&server)
        .await;
    let mut created = session_json();
    created["id"] = json!(NEW_ID);
    Mock::given(method("POST"))
        .and(path("/v1/sessions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(created))
        .expect(1)
        .mount(&server)
        .await;
    let cli = Cli::new(&server);
    cli.write_state("work");

    let out = cli.run(&["browser", "start", "--session", "work"]).await;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(cli.state("work").unwrap()["id"], NEW_ID);
    out
}

#[tokio::test]
async fn start_reports_the_session_it_replaced() {
    let out =
        start_replacing_work(ResponseTemplate::new(200).set_body_json(json!({"success": true})))
            .await;
    let data = &json_out(&out)["data"];
    assert_eq!(data["id"], NEW_ID);
    assert_eq!(data["replacedSessionId"], ID);
    assert_eq!(data["replacedSessionReleased"], true);
    assert!(String::from_utf8_lossy(&out.stderr).contains("replacing session \"work\""));
}

#[tokio::test]
async fn start_reports_a_replaced_session_it_could_not_release() {
    let out = start_replacing_work(ResponseTemplate::new(500)).await;
    let data = &json_out(&out)["data"];
    assert_eq!(data["id"], NEW_ID);
    assert_eq!(data["replacedSessionId"], ID);
    assert_eq!(data["replacedSessionReleased"], false);
    assert!(String::from_utf8_lossy(&out.stderr).contains("could not release session"));
}

#[tokio::test]
async fn screenshots_are_written_to_the_output_path() {
    let server = MockServer::start().await;
    let data = base64::engine::general_purpose::STANDARD.encode(b"PNGDATA");
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .and(body_partial_json(
            json!({"commands": [{"command": "screenshot", "format": "jpeg"}]}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(
            "op_1",
            json!([{"ok": true, "effect": "none", "data": data, "format": "jpeg"}]),
        )))
        .expect(1)
        .mount(&server)
        .await;
    let cli = Cli::new(&server);
    cli.write_state("s");
    let work = tempfile::tempdir().unwrap();

    let out = cli
        .run_in(
            work.path(),
            &["browser", "screenshot", "-o", "shot.jpg", "--session", "s"],
        )
        .await;
    assert!(out.status.success(), "{out:?}");
    let saved = work.path().join("shot.jpg");
    assert_eq!(std::fs::read(&saved).unwrap(), b"PNGDATA");
    let result = &json_out(&out)["data"]["results"][0];
    assert!(result.get("data").is_none());
    assert!(result["path"].as_str().unwrap().ends_with("shot.jpg"));
}

#[tokio::test]
async fn the_default_session_starts_on_first_use() {
    let server = MockServer::start().await;
    let mut created = session_json();
    created["timeout"] = json!(900_000);
    Mock::given(method("POST"))
        .and(path("/v1/sessions"))
        .and(body_partial_json(
            json!({"timeout": 900_000, "inactivityTimeout": 600_000}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(created))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(
            "op_1",
            json!([{"ok": true, "effect": "applied"}]),
        )))
        .expect(1)
        .mount(&server)
        .await;
    let cli = Cli::new(&server);

    let out = cli
        .run(&["browser", "navigate", "https://example.com"])
        .await;
    assert!(out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(
            "note: started session \"default\". It ends after 15m, or after 10m without commands. Stop it with `steel browser stop`."
        ),
        "{err}"
    );
    assert!(!err.contains("warning:"), "{err}");
    assert_eq!(cli.state("default").unwrap()["next"], "op_1");
}

#[tokio::test]
async fn removed_commands_fail_without_calling_the_api() {
    let server = MockServer::start().await;
    let cli = Cli::new(&server);

    let out = cli.run(&["browser", "cookies"]).await;
    assert!(!out.status.success());
    assert!(
        json_out(&out)["error"]
            .as_str()
            .unwrap()
            .contains("removed in 0.5")
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    assert!(cli.state("default").is_none());
}

#[tokio::test]
async fn batch_sends_one_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(commands_path()))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(
            "op_1",
            json!([
                {"ok": true, "effect": "applied"},
                {"ok": true, "effect": "applied"},
                {"ok": true, "effect": "none", "snapshotId": "s-2", "snapshot": "- textbox \"City\" [ref=e3]: Seoul"}
            ]),
        )))
        .expect(1)
        .mount(&server)
        .await;
    let cli = Cli::new(&server);
    cli.write_state("s");

    let out = cli
        .run(&[
            "browser",
            "batch",
            "fill e3 Seoul",
            "click e5",
            "snapshot -c",
            "--session",
            "s",
        ])
        .await;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        command_bodies(&server).await[0]["commands"],
        json!([
            {"command": "fill", "target": "e3", "value": "Seoul"},
            {"command": "click", "target": "e5"},
            {"command": "snapshot", "compact": true}
        ])
    );
    assert_eq!(cli.state("s").unwrap()["snapshot"]["compact"], true);
}

async fn session_bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/v1/sessions")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

async fn refuse_captcha(server: &MockServer, code: &str) {
    refuse_captcha_with(server, code, None).await;
}

async fn refuse_captcha_with(server: &MockServer, code: &str, unlock_url: Option<&str>) {
    let mut body = json!({
        "error": "Bad Request",
        "code": code,
        "message": "Captcha solving is not available on the hobby plan.",
        "param": "solveCaptcha"
    });
    if let Some(url) = unlock_url {
        body["unlockUrl"] = json!(url);
    }
    Mock::given(method("POST"))
        .and(path("/v1/sessions"))
        .and(body_partial_json(json!({"solveCaptcha": true})))
        .respond_with(ResponseTemplate::new(400).set_body_json(body))
        .with_priority(1)
        .mount(server)
        .await;
}

async fn accept_sessions(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/sessions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(session_json()))
        .with_priority(2)
        .mount(server)
        .await;
}

#[tokio::test]
async fn stealth_starts_without_captcha_when_the_plan_refuses_it() {
    for code in ["plan_feature_unavailable", "deposit_required"] {
        let server = MockServer::start().await;
        refuse_captcha(&server, code).await;
        accept_sessions(&server).await;
        let cli = Cli::new(&server);

        let started = cli.run(&["browser", "start", "--stealth"]).await;
        assert!(started.status.success(), "{started:?}");
        let out = json_out(&started);
        assert_eq!(out["data"]["id"], ID);
        assert!(
            out["data"]["notes"][0]
                .as_str()
                .is_some_and(|note| note.contains("without CAPTCHA solving"))
        );
        assert!(String::from_utf8_lossy(&started.stderr).contains("without CAPTCHA solving"));
        let bodies = session_bodies(&server).await;
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0]["solveCaptcha"], true);
        assert_eq!(bodies[0]["stealth"], true);
        assert!(bodies[1].get("solveCaptcha").is_none());
        assert_eq!(bodies[1]["stealth"], true);
        assert!(bodies[1].get("stealthConfig").is_none());
    }
}

async fn refuse_stealth_browser(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/sessions"))
        .and(body_partial_json(json!({"stealth": true})))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": "Forbidden",
            "code": "stealth_browser_locked",
            "param": "stealth",
            "message": "The Stealth browser needs a verified account.",
            "unlockUrl": "https://app.steel.dev/overview?open=verify-account"
        })))
        .with_priority(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn stealth_starts_a_plain_session_when_the_account_is_not_verified() {
    let server = MockServer::start().await;
    refuse_stealth_browser(&server).await;
    accept_sessions(&server).await;
    let cli = Cli::new(&server);

    let started = cli.run(&["browser", "start", "--stealth"]).await;
    assert!(started.status.success(), "{started:?}");
    let note = json_out(&started)["data"]["notes"][0]
        .as_str()
        .unwrap()
        .to_string();
    assert!(note.contains("without the Stealth browser"), "{note}");
    assert!(note.contains("Tell your user"), "{note}");
    assert!(
        note.contains("https://app.steel.dev/overview?open=verify-account"),
        "{note}"
    );
    let bodies = session_bodies(&server).await;
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["stealth"], true);
    assert!(bodies[1].get("stealth").is_none());
    assert!(bodies[1].get("solveCaptcha").is_none());
}

#[tokio::test]
async fn an_explicit_captcha_request_keeps_the_stealth_refusal() {
    let server = MockServer::start().await;
    refuse_stealth_browser(&server).await;
    accept_sessions(&server).await;
    let cli = Cli::new(&server);

    let refused = cli
        .run(&["browser", "start", "--stealth", "--solve-captcha"])
        .await;
    assert!(!refused.status.success());
    assert_eq!(session_bodies(&server).await.len(), 1);
}

#[tokio::test]
async fn a_dropped_captcha_points_to_verifying_the_account() {
    let cases = [
        (
            Some("https://app.steel.dev/settings/billing?verify=1"),
            "https://app.steel.dev/settings/billing?verify=1",
        ),
        (None, "https://app.steel.dev/overview?open=verify-account"),
    ];
    for (unlock_url, expected) in cases {
        let server = MockServer::start().await;
        refuse_captcha_with(&server, "deposit_required", unlock_url).await;
        accept_sessions(&server).await;
        let cli = Cli::new(&server);

        let started = cli.run(&["browser", "start", "--stealth"]).await;
        assert!(started.status.success(), "{started:?}");
        let note = json_out(&started)["data"]["notes"][0]
            .as_str()
            .unwrap()
            .to_string();
        assert!(note.contains("Tell your user"), "{note}");
        assert!(note.contains(expected), "{note}");
        assert!(String::from_utf8_lossy(&started.stderr).contains(expected));
    }

    let server = MockServer::start().await;
    refuse_captcha(&server, "plan_feature_unavailable").await;
    accept_sessions(&server).await;
    let cli = Cli::new(&server);
    let started = cli.run(&["browser", "start", "--stealth"]).await;
    assert!(started.status.success(), "{started:?}");
    let note = json_out(&started)["data"]["notes"][0]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!note.contains("verify-account"), "{note}");
}

#[tokio::test]
async fn an_explicit_captcha_request_is_never_dropped() {
    let server = MockServer::start().await;
    refuse_captcha(&server, "plan_feature_unavailable").await;
    accept_sessions(&server).await;
    let cli = Cli::new(&server);

    let refused = cli
        .run(&["browser", "start", "--stealth", "--solve-captcha"])
        .await;
    assert!(!refused.status.success());
    assert_eq!(json_out(&refused)["error_code"], "request_failed");
    assert_eq!(session_bodies(&server).await.len(), 1);
    assert!(cli.state("default").is_none());
}

#[tokio::test]
async fn proxy_takes_a_url_and_residential_means_a_steel_proxy() {
    let server = MockServer::start().await;
    accept_sessions(&server).await;
    let cli = Cli::new(&server);

    let aliased = cli
        .run(&["browser", "start", "--proxy", "residential"])
        .await;
    assert!(aliased.status.success(), "{aliased:?}");
    assert!(
        json_out(&aliased)["data"]["notes"][0]
            .as_str()
            .is_some_and(|note| note.contains("--use-proxy"))
    );

    let steel = cli.run(&["browser", "start", "--use-proxy"]).await;
    assert!(steel.status.success(), "{steel:?}");

    let own = cli
        .run(&[
            "browser",
            "start",
            "-p",
            "http://user:pass@proxy.example:8080",
        ])
        .await;
    assert!(own.status.success(), "{own:?}");

    let bodies = session_bodies(&server).await;
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[0]["useProxy"], true);
    assert!(bodies[0].get("proxyUrl").is_none());
    assert_eq!(bodies[1]["useProxy"], true);
    assert_eq!(bodies[2]["proxyUrl"], "http://user:pass@proxy.example:8080");
    assert!(bodies[2].get("useProxy").is_none());

    for value in ["proxy.example:8080", "not a url"] {
        let invalid = cli.run(&["browser", "start", "--proxy", value]).await;
        assert_eq!(json_out(&invalid)["error_code"], "invalid_input", "{value}");
    }
    assert_eq!(session_bodies(&server).await.len(), 3);
}

#[tokio::test]
async fn project_comes_from_the_flag_or_steel_project_id() {
    let server = MockServer::start().await;
    accept_sessions(&server).await;
    let cli = Cli::new(&server);

    let flagged = cli.run(&["browser", "start", "--project", "p-flag"]).await;
    assert!(flagged.status.success(), "{flagged:?}");

    let from_env = cli
        .command(cli.config.path(), &["browser", "start"])
        .env("STEEL_PROJECT_ID", "p-env")
        .output()
        .await
        .unwrap();
    assert!(from_env.status.success(), "{from_env:?}");

    let bodies = session_bodies(&server).await;
    assert_eq!(bodies[0]["projectId"], "p-flag");
    assert_eq!(bodies[1]["projectId"], "p-env");
}

#[tokio::test]
async fn an_organization_key_without_a_project_points_at_the_project_option() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/sessions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "Bad Request",
            "code": "project_required",
            "message": "This API key is scoped to the whole organization, so it binds to no project. Pass projectId to say which project this request is for.",
            "param": "projectId"
        })))
        .mount(&server)
        .await;
    let cli = Cli::new(&server);

    let refused = cli.run(&["browser", "start"]).await;
    let out = json_out(&refused);
    assert_eq!(out["error_code"], "request_failed");
    assert!(
        out["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("--project"))
    );
}
