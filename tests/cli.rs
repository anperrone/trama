//! Exercise the actual binary with an isolated home and no provider credentials.
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn cli(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_trama"));
    cmd.current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("TRAMA_HOME", dir.join("home"))
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    cmd
}

fn run(cmd: &mut Command, stdin: &str) -> Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn check_and_gateway_use_the_effective_model_before_validation() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    success(cli(dir).arg("init").output().unwrap());
    success(cli(dir).arg("trust").output().unwrap());
    std::fs::write(dir.join("home/config.toml"), "[models]\ndefault = 'unknown/unused'").unwrap();
    let check = success(
        cli(dir)
            .env("TRAMA_MODEL", "anthropic/env")
            .arg("check")
            .output()
            .unwrap(),
    );
    assert!(check.contains("anthropic/env"));
    let check = success(
        cli(dir)
            .env("TRAMA_MODEL", "anthropic/env")
            .args(["check", "-m", "anthropic/flag"])
            .output()
            .unwrap(),
    );
    assert!(check.contains("anthropic/flag") && !check.contains("anthropic/env"));
    #[cfg(feature = "gateway")]
    {
        let output = cli(dir).args(["gateway", "-m", "anthropic/flag"]).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("no channel enabled"));
    }
}

#[test]
fn invalid_input_exits_without_creating_a_transcript() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [
        vec!["--json"],
        vec!["--resume", "missing"],
        vec!["--continue"],
        vec!["-p", "-"],
        vec!["--model", "bad", "check"],
    ] {
        let output = run(cli(tmp.path()).args(args), "");
        assert!(!output.status.success());
        assert!(!output.stderr.is_empty());
    }
    assert!(!tmp.path().join("home/sessions").exists());
}

#[cfg(all(feature = "gateway", feature = "openai"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_accepts_a_bom_and_terminal_resume_uses_the_same_conversation() {
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| async move {
            tx.send(body).unwrap();
            let chunk = |delta: Value, reason: Value| {
                json!({
                    "id":"chatcmpl-test","object":"chat.completion.chunk","created":1,"model":"fixture",
                    "choices":[{"index":0,"delta":delta,"finish_reason":reason}]
                })
            };
            let start = chunk(json!({"role":"assistant","content":"hello fixture"}), Value::Null);
            let end = chunk(json!({}), json!("stop"));
            (
                [("content-type", "text/event-stream")],
                format!("\u{feff}data: {start}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::fs::create_dir(dir.join("home")).unwrap();
    std::fs::write(dir.join("home/config.toml"), format!(
        "[models]\ndefault = 'local/fixture'\n[providers.local]\nkind = 'openai-chat'\nbase_url = 'http://{address}/v1'\n"
    )).unwrap();
    let first = success(run(cli(dir).args(["--json", "-p", "-"]), "first question"));
    let report: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(report["model"], "local/fixture");
    assert_eq!(report["text"], "hello fixture");
    assert!(report["usage"]["output_tokens"].is_number());
    let id = report["session"].as_str().unwrap();
    assert!(requests.try_recv().unwrap().to_string().contains("first question"));
    let second = success(run(cli(dir).args(["-c", "-p", "second question"]), ""));
    assert!(second.contains("hello fixture"));
    let request = requests.try_recv().unwrap().to_string();
    assert!(request.contains("first question") && request.contains("second question"));
    assert!(success(cli(dir).arg("sessions").output().unwrap()).contains(id));
    let terminal = success(run(
        cli(dir).args(["-r", id]),
        "/help\n/status\n/model\n/plan on\n/tools\n/skills\n/sessions\n/quit\n",
    ));
    assert!(terminal.contains(id) && terminal.contains("read-only") && terminal.contains("local/fixture"));
    server.abort();
}
