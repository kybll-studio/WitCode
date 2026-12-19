mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use witcode_worktrees::layout::{
    is_managed_worktree_bucket, parse_gitdir_pointer, parse_managed_worktree_path, relative_path,
    safe_join_relative, MANAGED_WORKTREE_BUCKET_LENGTH,
};
use witcode_worktrees::{
    is_path_inside, is_same_path, map_project_roots_into_worktree, resolve_managed_worktree_root,
    WorktreeRemovalGate,
};

fn temp_base(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("witcode-worktrees-layout-{name}"))
}

#[test]
fn bucket_and_root_layout() {
    assert!(is_managed_worktree_bucket("0a1f"));
    assert!(is_managed_worktree_bucket("abcd"));
    assert!(is_managed_worktree_bucket("0000"));
    assert!(!is_managed_worktree_bucket("0A1F"));
    assert!(!is_managed_worktree_bucket("zzzz"));
    assert!(!is_managed_worktree_bucket("0a1"));
    assert!(!is_managed_worktree_bucket("0a1ff"));
    assert!(!is_managed_worktree_bucket(""));
    assert_eq!(MANAGED_WORKTREE_BUCKET_LENGTH, 4);

    let data = temp_base("root");
    let root = resolve_managed_worktree_root(&data);
    assert_eq!(root, data.join(".witcode").join("worktrees"));
}

#[test]
fn parse_managed_worktree_path_checks_layout_and_rejects_escapes() {
    let base = temp_base("parse");
    let managed_root = base.join("managed");
    let worktree = managed_root.join("0a1f").join("repo");
    let parts = parse_managed_worktree_path(&managed_root, &worktree).expect("valid layout");
    assert_eq!(parts.bucket, "0a1f");
    assert_eq!(parts.name, "repo");
    assert!(is_same_path(&parts.worktree_root, &worktree));
    assert_eq!(parts.relative_path, "");

    let nested = worktree.join("src").join("lib");
    let parts = parse_managed_worktree_path(&managed_root, &nested).expect("nested path");
    assert!(is_same_path(&parts.worktree_root, &worktree));
    assert_eq!(
        Path::new(&parts.relative_path),
        Path::new("src").join("lib")
    );

    let invalid = [
        managed_root.clone(),
        managed_root.join("0a1f"),
        managed_root.join("0A1F").join("repo"),
        managed_root.join("zzzz").join("repo"),
        managed_root.join("0a1").join("repo"),
        managed_root.join("abcde").join("repo"),
        managed_root
            .join("0a1f")
            .join("repo")
            .join("..")
            .join("..")
            .join("other"),
        base.join("managed-evil").join("0a1f").join("repo"),
        base.join("elsewhere").join("0a1f").join("repo"),
    ];
    for candidate in &invalid {
        assert!(
            parse_managed_worktree_path(&managed_root, candidate).is_none(),
            "should reject {}",
            candidate.display()
        );
    }
}

#[test]
fn safe_join_and_relative_path_helpers() {
    let root = temp_base("safe").join("root");
    let joined = safe_join_relative(&root, "dir/sub/file.txt").expect("relative path");
    assert_eq!(joined, root.join("dir").join("sub").join("file.txt"));

    for bad in [
        "",
        ".",
        "..",
        "../escape.txt",
        "a/../../escape.txt",
        "a/../b.txt",
        "a/..",
    ] {
        assert!(
            safe_join_relative(&root, bad).is_err(),
            "should reject {bad}"
        );
    }
    let absolute = root.join("inside.txt");
    assert!(safe_join_relative(&root, &path_string(&absolute)).is_err());
    assert!(safe_join_relative(&root, "/etc/passwd").is_err());

    let base = temp_base("relative");
    assert_eq!(
        relative_path(&base, &base.join("a").join("b")),
        PathBuf::from("a").join("b")
    );
    assert_eq!(
        relative_path(&base.join("a"), &base.join("b")),
        PathBuf::from("..").join("b")
    );
    assert_eq!(relative_path(&base, &base), PathBuf::new());

    assert_eq!(
        parse_gitdir_pointer("gitdir: ../.git/worktrees/repo\n"),
        Some("../.git/worktrees/repo".to_owned())
    );
    assert_eq!(parse_gitdir_pointer("no pointer here"), None);
    assert_eq!(parse_gitdir_pointer("gitdir:   \n"), None);

    assert!(is_path_inside(
        Path::new(&path_string(&base)),
        &base.join("a").join("b")
    ));
    assert!(!is_path_inside(
        Path::new(&path_string(&base)),
        &base.with_file_name(format!(
            "{}-evil",
            base.file_name().unwrap().to_string_lossy()
        ))
    ));
}

#[test]
fn map_project_roots_into_worktree_maps_inside_roots_and_drops_cwd() {
    let base = temp_base("map");
    let source = base.join("repo");
    let worktree = base.join("worktrees").join("0a1f").join("repo");
    let other = base.join("other");
    let app = source.join("packages").join("app");
    let cwd = worktree.join("packages").join("app");
    let roots = vec![
        path_string(&source),
        path_string(&app),
        path_string(&other),
        path_string(&source),
    ];
    let mapped = map_project_roots_into_worktree(
        &roots,
        &path_string(&source),
        &path_string(&worktree),
        &path_string(&cwd),
    );
    assert_eq!(mapped.len(), 2);
    assert!(is_same_path(Path::new(&mapped[0]), &worktree));
    assert!(is_same_path(Path::new(&mapped[1]), &other));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removal_gate_leases_session_operations_and_settle() {
    let base = temp_base("gate");
    let root = path_string(&base.join("managed").join("0a1f").join("repo"));
    let child = path_string(&base.join("managed").join("0a1f").join("repo").join("sub"));
    let sibling = path_string(&base.join("managed").join("0a1f").join("repo2"));
    let elsewhere = path_string(&base.join("elsewhere"));

    let gate = WorktreeRemovalGate::new();
    assert!(gate.acquire(&root));
    assert!(!gate.acquire(&root));
    assert!(!gate.acquire(&child));
    assert!(gate.acquire(&sibling));
    assert!(gate.is_removing(&child));
    assert!(gate.is_removing(&sibling));
    assert!(!gate.is_removing(&elsewhere));
    gate.release(&sibling);
    assert!(!gate.is_removing(&sibling));

    // Checking lease: cwd inside -> reject; cwd outside -> allowed; unknown cwd -> reject.
    let reject_cwd = gate
        .run_session_operation(
            "s1",
            || async { Ok(Some(child.clone())) },
            || async { Ok(1) },
        )
        .await
        .unwrap_err();
    assert_eq!(reject_cwd.message(), "worktree.removing");
    let allowed = gate
        .run_session_operation(
            "s2",
            || async { Ok(Some(elsewhere.clone())) },
            || async { Ok(42) },
        )
        .await
        .unwrap();
    assert_eq!(allowed, 42);
    let unknown_cwd = gate
        .run_session_operation("s3", || async { Ok(None) }, || async { Ok(1) })
        .await
        .unwrap_err();
    assert_eq!(unknown_cwd.message(), "worktree.removing");

    // Relaxed lease: cwd outside allowed, unknown cwd allowed, released session rejected.
    gate.relax(&root, &["sess_released".to_owned()]);
    assert_eq!(
        gate.run_session_operation("s4", || async { Ok(None) }, || async { Ok(7) })
            .await
            .unwrap(),
        7
    );
    let released = gate
        .run_session_operation(
            "sess_released",
            || async { Ok(Some(elsewhere.clone())) },
            || async { Ok(1) },
        )
        .await
        .unwrap_err();
    assert_eq!(released.message(), "worktree.removing");
    let inside = gate
        .run_session_operation(
            "s5",
            || async { Ok(Some(child.clone())) },
            || async { Ok(1) },
        )
        .await
        .unwrap_err();
    assert_eq!(inside.message(), "worktree.removing");

    // Release clears all rejections.
    gate.release(&root);
    assert_eq!(
        gate.run_session_operation(
            "sess_released",
            || async { Ok(Some(child.clone())) },
            || async { Ok(9) },
        )
        .await
        .unwrap(),
        9
    );

    // settle waits for operations already in flight.
    let gate = Arc::new(WorktreeRemovalGate::new());
    let operation_gate = Arc::new(tokio::sync::Notify::new());
    let started = Arc::new(tokio::sync::Notify::new());
    let task_gate = Arc::clone(&gate);
    let task_operation = Arc::clone(&operation_gate);
    let task_started = Arc::clone(&started);
    let task = tokio::spawn(async move {
        task_gate
            .run_session_operation(
                "session",
                || async { Ok(None) },
                || async {
                    task_started.notify_one();
                    task_operation.notified().await;
                    Ok(())
                },
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("operation should start");
    let settle_gate = Arc::clone(&gate);
    let settle_task = tokio::spawn(async move { settle_gate.settle().await });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(!settle_task.is_finished());
    operation_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), settle_task)
        .await
        .expect("settle should finish")
        .unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(gate.active_operation_count(), 0);
}
