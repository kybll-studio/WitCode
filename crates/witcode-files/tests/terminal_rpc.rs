mod common;

use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{args, call_args, get_str, obj, rpc_error, s, Harness};
use witcode_files::terminal::register_terminal_service;
use witcode_files::{
    resolve_terminal_cwd, resolve_terminal_shell, TerminalService, TerminalServiceOptions,
};
use witcode_rpc::{EventSubscription, Value};

const MARKER: &str = "WITCODE_PTY_OK";

fn line_ending() -> &'static str {
    if cfg!(windows) {
        "\r\n"
    } else {
        "\r"
    }
}

fn override_shell() -> String {
    #[cfg(windows)]
    {
        std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_owned())
    }
    #[cfg(not(windows))]
    {
        "/bin/sh".to_owned()
    }
}

async fn register_service(
    harness: &Harness,
    options: TerminalServiceOptions,
) -> (Arc<TerminalService>, witcode_rpc::Channel) {
    let service = Arc::new(TerminalService::with_options(options));
    register_terminal_service(&harness.server, Arc::clone(&service));
    (service, harness.channel("terminal"))
}

fn feed_echo_commands(shell: &str) -> Vec<String> {
    let lower = shell.to_lowercase();
    let ending = line_ending();
    if lower.contains("cmd") && !lower.contains("powershell") {
        vec![
            format!("set A=WITCODE{ending}"),
            format!("set B=PTY_OK{ending}"),
            format!("echo %A%_%B%{ending}"),
        ]
    } else if lower.contains("powershell") || lower.contains("pwsh") {
        vec![format!("Write-Output ('WITCODE' + '_PTY_OK'){ending}")]
    } else {
        vec![format!("printf 'WITCODE%s\\n' _PTY_OK{ending}")]
    }
}

async fn write_line(
    channel: &witcode_rpc::Channel,
    id: &str,
    data: &str,
) -> Result<Value, witcode_rpc::Error> {
    channel
        .call(
            "write",
            call_args(obj(vec![("id", s(id)), ("data", s(data))])),
        )
        .await
}

async fn collect_until(
    channel: &witcode_rpc::Channel,
    id: &str,
    subscription: &mut EventSubscription,
    needle: &str,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    let mut output = String::new();
    let mut dsr_responses = 0usize;
    while !output.contains(needle) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for {needle:?}; output so far: {output:?}"
        );
        let event = tokio::time::timeout(remaining, subscription.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}; output: {output:?}"))
            .expect("data event stream closed");
        if let Value::String(chunk) = event {
            output.push_str(&chunk);
            // The terminal service answers ConPTY's startup cursor-position
            // handshake itself. Any cursor query that still reaches the client
            // (e.g. emitted by a shell or TUI) is answered here the way
            // xterm.js would, so the harness continues to play the terminal
            // role for application-level queries.
            let dsr_queries = output.matches("\u{1b}[6n").count();
            while dsr_responses < dsr_queries {
                write_line(channel, id, "\u{1b}[1;1R").await.unwrap();
                dsr_responses += 1;
            }
        }
    }
    output
}

#[tokio::test]
async fn pty_echo_resize_listing_and_exit_event() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let harness = Harness::new().await;
    let (service, channel) = register_service(&harness, TerminalServiceOptions::default()).await;

    let created = channel
        .call(
            "create",
            call_args(obj(vec![
                ("cols", Value::Int(100)),
                ("rows", Value::Int(30)),
                ("cwd", s(&root.to_string_lossy())),
            ])),
        )
        .await
        .unwrap();
    let id = get_str(&created, "id").to_owned();
    assert_eq!(id, "0");
    let shell = get_str(&created, "shell").to_owned();
    assert!(!shell.is_empty());
    assert!(get_str(&created, "fontFamily").contains("monospace"));
    assert_eq!(get_str(&created, "fontFamilySource"), "fallback");
    if cfg!(windows) {
        let windows_pty = created.get("windowsPty").expect("windowsPty info");
        assert_eq!(get_str(windows_pty, "backend"), "conpty");
    }

    let mut data_sub = channel
        .listen("onDynamicData", Value::String(id.clone()))
        .await
        .unwrap();
    let mut exit_sub = channel
        .listen("onDynamicExit", Value::String(id.clone()))
        .await
        .unwrap();

    // Wait for the shell to be ready by draining any startup output, then run
    // an echo command that prints the marker only after shell evaluation.
    for command in feed_echo_commands(&shell) {
        write_line(&channel, &id, &command).await.unwrap();
        // For cmd's multi-step sequence, the final write must be followed by
        // reading; earlier writes are harmless.
        if !command.starts_with("echo") && shell.to_lowercase().contains("cmd") {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }
    let output = collect_until(
        &channel,
        &id,
        &mut data_sub,
        MARKER,
        Duration::from_secs(25),
    )
    .await;
    assert!(output.contains(MARKER), "PTY output: {output:?}");

    // Resize succeeds on a live session.
    let resized = channel
        .call(
            "resize",
            call_args(obj(vec![
                ("id", s(&id)),
                ("cols", Value::Int(120)),
                ("rows", Value::Int(40)),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(resized, Value::Undefined);

    // Listing by startup cwd.
    let under_root = channel
        .call(
            "listTerminalIdsUnderPath",
            call_args(obj(vec![("path", s(&root.to_string_lossy()))])),
        )
        .await
        .unwrap();
    assert_eq!(under_root, Value::Array(vec![Value::String(id.clone())]));
    let outside = root.parent().unwrap().join("definitely-not-a-child");
    let none = channel
        .call(
            "listTerminalIdsUnderPath",
            call_args(obj(vec![("path", s(&outside.to_string_lossy()))])),
        )
        .await
        .unwrap();
    assert_eq!(none, Value::Array(Vec::new()));

    // The child shell exits on its own; onDynamicExit fires with code 0 and
    // the terminal is removed from the registry.
    write_line(&channel, &id, &format!("exit{}", line_ending()))
        .await
        .unwrap();
    let exit_event = tokio::time::timeout(Duration::from_secs(20), exit_sub.recv())
        .await
        .expect("exit event timeout")
        .expect("exit event stream closed");
    assert_eq!(exit_event, Value::Int(0));
    assert_eq!(service.active_terminal_count(), 0);

    let gone = write_line(&channel, &id, "echo never\r\n")
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&gone).message,
        format!("Terminal not found: {id}")
    );
}

#[tokio::test]
async fn explicit_shell_echo_dispose_and_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let harness = Harness::new().await;
    let options = TerminalServiceOptions {
        shell_override: Some(override_shell()),
        cleanup_grace_ms: 200,
        ..TerminalServiceOptions::default()
    };
    let (service, channel) = register_service(&harness, options).await;

    let created = channel
        .call(
            "create",
            call_args(obj(vec![
                ("cols", Value::Int(80)),
                ("rows", Value::Int(24)),
                ("cwd", s(&root.to_string_lossy())),
            ])),
        )
        .await
        .unwrap();
    let first_id = get_str(&created, "id").to_owned();
    let shell = get_str(&created, "shell").to_owned();
    let second = channel
        .call(
            "create",
            call_args(obj(vec![
                ("cols", Value::Int(80)),
                ("rows", Value::Int(24)),
                ("cwd", s(&sub.to_string_lossy())),
            ])),
        )
        .await
        .unwrap();
    let second_id = get_str(&second, "id").to_owned();
    assert_eq!(service.active_terminal_count(), 2);

    let mut data_sub = channel
        .listen("onDynamicData", Value::String(first_id.clone()))
        .await
        .unwrap();
    for command in feed_echo_commands(&shell) {
        write_line(&channel, &first_id, &command).await.unwrap();
        if !command.starts_with("echo") && shell.to_lowercase().contains("cmd") {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }
    let output = collect_until(
        &channel,
        &first_id,
        &mut data_sub,
        MARKER,
        Duration::from_secs(20),
    )
    .await;
    assert!(output.contains(MARKER));

    let under_root = channel
        .call(
            "listTerminalIdsUnderPath",
            call_args(obj(vec![("path", s(&root.to_string_lossy()))])),
        )
        .await
        .unwrap();
    assert_eq!(
        under_root,
        Value::Array(vec![
            Value::String(first_id.clone()),
            Value::String(second_id.clone())
        ])
    );
    let under_sub = channel
        .call(
            "listTerminalIdsUnderPath",
            call_args(obj(vec![("path", s(&sub.to_string_lossy()))])),
        )
        .await
        .unwrap();
    assert_eq!(
        under_sub,
        Value::Array(vec![Value::String(second_id.clone())])
    );

    // Dispose kills the PTY and removes it; no exit event is required.
    let disposed = channel
        .call("dispose", call_args(obj(vec![("id", s(&first_id))])))
        .await
        .unwrap();
    assert_eq!(disposed, Value::Undefined);
    assert_eq!(service.active_terminal_count(), 1);
    // Disposing an unknown/already-disposed id is a no-op.
    channel
        .call("dispose", call_args(obj(vec![("id", s(&first_id))])))
        .await
        .unwrap();
    channel
        .call("dispose", call_args(obj(vec![("id", s("does-not-exist"))])))
        .await
        .unwrap();

    // Late subscriptions to a disposed terminal fail with an EventError.
    let late = witcode_rpc::ServerChannel::<String>::listen(
        &*service,
        Arc::new("ctx".to_owned()),
        "onDynamicData",
        Value::String(first_id.clone()),
        Arc::new(|_| {}),
    )
    .err()
    .expect("disposed terminal subscription must fail");
    assert_eq!(
        rpc_error(&late).message,
        format!("Terminal not found: {first_id}")
    );
    let bad_event = witcode_rpc::ServerChannel::<String>::listen(
        &*service,
        Arc::new("ctx".to_owned()),
        "onDidSomething",
        Value::String(second_id.clone()),
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event must fail");
    assert_eq!(
        rpc_error(&bad_event).message,
        "Event not found: onDidSomething"
    );

    channel
        .call("dispose", call_args(obj(vec![("id", s(&second_id))])))
        .await
        .unwrap();
    assert_eq!(service.active_terminal_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unattached_terminal_dispose_completes_without_dsr_client() {
    let temp = tempfile::tempdir().unwrap();
    let harness = Harness::new().await;
    let options = TerminalServiceOptions {
        shell_override: Some(override_shell()),
        cleanup_grace_ms: 200,
        ..TerminalServiceOptions::default()
    };
    let (service, channel) = register_service(&harness, options).await;

    // Dispose immediately after create, racing ConPTY's startup cursor query.
    let first = channel
        .call(
            "create",
            call_args(obj(vec![
                ("cols", Value::Int(80)),
                ("rows", Value::Int(24)),
                ("cwd", s(&temp.path().to_string_lossy())),
            ])),
        )
        .await
        .unwrap();
    let first_id = get_str(&first, "id").to_owned();
    channel
        .call("dispose", call_args(obj(vec![("id", s(&first_id))])))
        .await
        .unwrap();
    assert_eq!(service.active_terminal_count(), 0);

    // Leave a session running with no subscriber and no client answering
    // ConPTY's cursor-position query, then dispose it. On Windows, dropping
    // the PTY master calls ClosePseudoConsole, which used to block forever
    // when the inherit-cursor handshake was never answered.
    let second = channel
        .call(
            "create",
            call_args(obj(vec![
                ("cols", Value::Int(80)),
                ("rows", Value::Int(24)),
                ("cwd", s(&temp.path().to_string_lossy())),
            ])),
        )
        .await
        .unwrap();
    let second_id = get_str(&second, "id").to_owned();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let disposed = tokio::time::timeout(
        Duration::from_secs(10),
        channel.call("dispose", call_args(obj(vec![("id", s(&second_id))]))),
    )
    .await
    .expect("dispose must not block on ConPTY teardown")
    .unwrap();
    assert_eq!(disposed, Value::Undefined);
    assert_eq!(service.active_terminal_count(), 0);
}

#[tokio::test]
async fn validation_fallback_and_unknown_methods() {
    let temp = tempfile::tempdir().unwrap();
    let harness = Harness::new().await;
    let (service, channel) = register_service(&harness, TerminalServiceOptions::default()).await;

    for (cols, rows) in [(0, 24), (80, 0), (70000, 10)] {
        let error = channel
            .call(
                "create",
                call_args(obj(vec![
                    ("cols", Value::Int(cols)),
                    ("rows", Value::Int(rows)),
                ])),
            )
            .await
            .unwrap_err();
        assert!(rpc_error(&error)
            .message
            .contains("Invalid params for create"));
        assert_eq!(service.active_terminal_count(), 0);
    }

    let missing = channel
        .call(
            "write",
            call_args(obj(vec![("id", s("42")), ("data", s("x"))])),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&missing).message, "Terminal not found: 42");

    let unknown = channel.call("attach", args(vec![])).await.unwrap_err();
    assert_eq!(rpc_error(&unknown).message, "Method not found: attach");

    // Shell/cwd resolution returns usable values in this environment.
    let shell = resolve_terminal_shell().unwrap();
    assert!(!shell.is_empty());
    let cwd = resolve_terminal_cwd(Some(&temp.path().join("missing").to_string_lossy())).unwrap();
    assert!(std::path::Path::new(&cwd).is_dir());
    let explicit = resolve_terminal_cwd(Some(&temp.path().to_string_lossy())).unwrap();
    assert_eq!(explicit, temp.path().to_string_lossy());
}
