//! Regression tests for Glob/Grep cancellation, heavy-directory skipping,
//! traversal budgets and async-runtime responsiveness.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use witcode_tools::tool::handlers::glob::GlobHandler;
use witcode_tools::tool::handlers::grep::GrepHandler;
use witcode_tools::{CancelToken, CoreErrorType, ToolContext, ToolError, ToolHandler};

fn write_file(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn build_large_tree(root: &Path, dirs: usize, files_per_dir: usize) {
    for dir_index in 0..dirs {
        for file_index in 0..files_per_dir {
            write_file(
                root,
                &format!("dir_{dir_index:03}/file_{file_index:03}.txt"),
                "needle line\n",
            );
        }
    }
}

fn build_heavy_tree(root: &Path) {
    write_file(root, "src/ok.rs", "fn ok() { let _ = \"needle\"; }\n");
    write_file(root, "README.md", "needle docs\n");
    write_file(root, ".git/config", "[core]\n\tneedle = true\n");
    for index in 0..80 {
        write_file(
            root,
            &format!("node_modules/pkg/mod_{index:02}.js"),
            "module.exports = \"needle\";\n",
        );
        write_file(
            root,
            &format!("target/debug/gen_{index:02}.rs"),
            "fn generated() { let _ = \"needle\"; }\n",
        );
    }
}

#[tokio::test]
async fn glob_double_star_star_skips_heavy_dirs_and_returns_quickly() {
    let dir = tempfile::tempdir().unwrap();
    build_heavy_tree(dir.path());
    let ctx = ToolContext::new(dir.path(), dir.path(), "glob-skip");

    let started = Instant::now();
    let output = GlobHandler
        .handle(json!({"pattern": "**/*"}), &ctx)
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "Glob **/* traversal took too long"
    );
    assert_eq!(output["truncated"], false);
    let mut names: Vec<String> = output["filenames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(names, vec!["README.md", "src/ok.rs"]);

    let js = GlobHandler
        .handle(json!({"pattern": "**/*.js"}), &ctx)
        .await
        .unwrap();
    assert_eq!(js["numFiles"], 0);
}

#[tokio::test]
async fn grep_skips_heavy_dirs() {
    let dir = tempfile::tempdir().unwrap();
    build_heavy_tree(dir.path());
    let ctx = ToolContext::new(dir.path(), dir.path(), "grep-skip");

    let started = Instant::now();
    let files = GrepHandler
        .handle(json!({"pattern": "needle"}), &ctx)
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(files["mode"], "files_with_matches");
    let mut names: Vec<String> = files["filenames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(names, vec!["README.md", "src/ok.rs"]);
    assert_eq!(files["numFiles"], 2);
    assert_eq!(files["numMatches"], 2);

    let content = GrepHandler
        .handle(
            json!({"pattern": "needle", "output_mode": "content", "glob": "**/*"}),
            &ctx,
        )
        .await
        .unwrap();
    let text = content["content"].as_str().unwrap();
    assert!(text.contains("README.md:1:"), "content: {text}");
    assert!(text.contains("src/ok.rs:1:"), "content: {text}");
    assert!(!text.contains("node_modules"), "content: {text}");
    assert!(!text.contains("target"), "content: {text}");
    assert!(!text.contains(".git"), "content: {text}");
}

#[tokio::test]
async fn glob_and_grep_pre_cancelled_return_tool_cancelled_quickly() {
    let dir = tempfile::tempdir().unwrap();
    build_large_tree(dir.path(), 12, 12);
    let cancel = CancelToken::new();
    cancel.cancel();
    let ctx = ToolContext::new(dir.path(), dir.path(), "pre-cancel").with_cancel(cancel);

    let started = Instant::now();
    let glob = GlobHandler
        .handle(json!({"pattern": "**/*"}), &ctx)
        .await
        .unwrap_err();
    match glob {
        ToolError::Core(core) => {
            assert_eq!(core.error_type, CoreErrorType::ToolCancelled);
            assert_eq!(core.message, "Glob was cancelled");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(2));

    let started = Instant::now();
    let grep = GrepHandler
        .handle(json!({"pattern": "needle"}), &ctx)
        .await
        .unwrap_err();
    match grep {
        ToolError::Core(core) => {
            assert_eq!(core.error_type, CoreErrorType::ToolCancelled);
            assert_eq!(core.message, "Grep was cancelled");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn glob_and_grep_cancel_while_traversal_is_running() {
    let dir = tempfile::tempdir().unwrap();
    build_large_tree(dir.path(), 16, 16);

    // Glob **/* cancellation through the handler's select/spawn_blocking path.
    {
        let cancel = CancelToken::new();
        let ctx =
            ToolContext::new(dir.path(), dir.path(), "glob-cancel").with_cancel(cancel.clone());
        let started = Instant::now();
        let cancel_when_running = async {
            // Let the handler spawn its blocking traversal, then cancel while
            // the walk is still in flight.
            tokio::task::yield_now().await;
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(
            GlobHandler.handle(json!({"pattern": "**/*"}), &ctx),
            cancel_when_running
        );
        match result {
            Err(ToolError::Core(core)) => {
                assert_eq!(core.error_type, CoreErrorType::ToolCancelled);
                assert_eq!(core.message, "Glob was cancelled");
            }
            other => panic!("expected Glob cancellation, got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    // Grep cancellation through the handler's select/spawn_blocking path.
    {
        let cancel = CancelToken::new();
        let ctx =
            ToolContext::new(dir.path(), dir.path(), "grep-cancel").with_cancel(cancel.clone());
        let started = Instant::now();
        let cancel_when_running = async {
            tokio::task::yield_now().await;
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(
            GrepHandler.handle(json!({"pattern": "needle"}), &ctx),
            cancel_when_running
        );
        match result {
            Err(ToolError::Core(core)) => {
                assert_eq!(core.error_type, CoreErrorType::ToolCancelled);
                assert_eq!(core.message, "Grep was cancelled");
            }
            other => panic!("expected Grep cancellation, got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}

#[tokio::test]
async fn glob_and_grep_do_not_block_the_async_runtime() {
    let dir = tempfile::tempdir().unwrap();
    build_large_tree(dir.path(), 10, 10);
    let ctx = ToolContext::new(dir.path(), dir.path(), "nonblocking");

    let ticks = Arc::new(AtomicUsize::new(0));
    let ticker = tokio::spawn({
        let ticks = Arc::clone(&ticks);
        async move {
            loop {
                tokio::task::yield_now().await;
                ticks.fetch_add(1, Ordering::Relaxed);
            }
        }
    });

    let glob = GlobHandler
        .handle(json!({"pattern": "**/*"}), &ctx)
        .await
        .unwrap();
    let glob_ticks = ticks.load(Ordering::Relaxed);
    assert!(glob["numFiles"].as_u64().unwrap() > 0);
    assert!(
        glob_ticks > 0,
        "Glob blocked the async worker thread during filesystem traversal"
    );

    ticks.store(0, Ordering::Relaxed);
    let grep = GrepHandler
        .handle(json!({"pattern": "needle"}), &ctx)
        .await
        .unwrap();
    let grep_ticks = ticks.load(Ordering::Relaxed);
    assert!(grep["numFiles"].as_u64().unwrap() > 0);
    assert!(
        grep_ticks > 0,
        "Grep blocked the async worker thread during file search"
    );

    ticker.abort();
}
