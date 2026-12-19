mod common;

use std::fs;
use std::sync::Arc;

use common::{args, call_args, get_bool, get_i64, get_str, obj, rpc_error, s, Harness};
use witcode_files::file_service::register_file_service;
use witcode_files::util::utf16_len;
use witcode_files::{
    unpack_workspace_file_entries, FileService, FileServiceOptions, WorkspaceFileEntry,
};
use witcode_rpc::{Channel, Value};
use witcode_storage::paths::WitcodePaths;

fn register_file(harness: &Harness, service: Arc<FileService>) -> Channel {
    register_file_service(&harness.server, service);
    harness.channel("file")
}

fn setup_service(root: &std::path::Path) -> (Arc<FileService>, std::path::PathBuf) {
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let paths = WitcodePaths::with_base_dir(root.join("data"));
    let service = Arc::new(FileService::with_options(FileServiceOptions {
        paths: Some(paths),
        home_dir: Some(home.clone()),
        ..FileServiceOptions::default()
    }));
    (service, home)
}

fn sample_workspace(root: &std::path::Path) {
    fs::write(root.join("hello.txt"), b"line1\nline2\nline3\n").unwrap();
    fs::write(root.join("binary.bin"), [0u8, 1, 2, 3, 255]).unwrap();
    fs::write(root.join("image.png"), [137u8, 80, 78, 71]).unwrap();
    fs::write(root.join(".env"), b"SECRET=1").unwrap();
    fs::write(root.join(".gitignore"), b"node_modules/\n*.log\n/dist/\n").unwrap();
    fs::write(root.join("index.html"), "<h1>Hello</h1>").unwrap();
    fs::write(root.join("中文😀.txt"), "内容").unwrap();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn lib() {}").unwrap();
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    fs::write(root.join("node_modules/pkg/index.js"), "ignored").unwrap();
    fs::create_dir_all(root.join("dist")).unwrap();
    fs::write(root.join("dist/app.js"), "ignored by .gitignore dist/").unwrap();
    fs::create_dir_all(root.join("logs")).unwrap();
    fs::write(root.join("logs/app.log"), "ignored by *.log").unwrap();
    fs::create_dir_all(root.join(".github/workflows")).unwrap();
    fs::write(root.join(".github/workflows/ci.yml"), "name: ci").unwrap();
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("bin/tool.exe"), "binary ext").unwrap();
    fs::create_dir_all(root.join("docs/notes")).unwrap();
    fs::write(root.join("docs/notes/readme.md"), "notes").unwrap();
}

#[tokio::test]
async fn readdir_stat_existence_and_resolve_path() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    sample_workspace(root);
    let (service, _home) = setup_service(root);
    let harness = Harness::new().await;
    let channel = register_file(&harness, service);

    // readdir hides dotfiles by default and lists directories first.
    let entries = channel
        .call(
            "readdir",
            call_args(obj(vec![("path", s(&root.to_string_lossy()))])),
        )
        .await
        .unwrap();
    let entries = entries.as_array().unwrap();
    let names: Vec<&str> = entries.iter().map(|entry| get_str(entry, "name")).collect();
    assert!(!names.contains(&".env"));
    assert!(!names.contains(&".gitignore"));
    assert!(!names.contains(&".github"));
    assert!(names.contains(&"src"));
    assert_eq!(
        entries[0].get("type").and_then(Value::as_str),
        Some("directory")
    );
    let src_index = names.iter().position(|name| *name == "src").unwrap();
    let hello_index = names.iter().position(|name| *name == "hello.txt").unwrap();
    assert!(
        src_index < hello_index,
        "directories must sort before files"
    );
    assert!(!get_bool(&entries[hello_index], "isSymbolicLink"));

    let all_entries = channel
        .call(
            "readdir",
            call_args(obj(vec![
                ("path", s(&root.to_string_lossy())),
                ("includeHidden", Value::Bool(true)),
            ])),
        )
        .await
        .unwrap();
    let all_names: Vec<&str> = all_entries
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| get_str(entry, "name"))
        .collect();
    assert!(all_names.contains(&".env"));
    assert!(all_names.contains(&".github"));

    // stat file and directory.
    let file_stat = channel
        .call(
            "stat",
            call_args(obj(vec![(
                "path",
                s(&root.join("hello.txt").to_string_lossy()),
            )])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&file_stat, "type"), "file");
    assert_eq!(get_i64(&file_stat, "size"), 18);
    assert!(file_stat.get("mtimeMs").is_some());
    let dir_stat = channel
        .call(
            "stat",
            call_args(obj(vec![("path", s(&root.to_string_lossy()))])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&dir_stat, "type"), "directory");
    assert!(dir_stat.get("size").is_none());
    assert!(dir_stat.get("mtimeMs").is_none());

    // checkFilesExist: only regular files count, dirs/missing are false.
    let existing = channel
        .call(
            "checkFilesExist",
            call_args(obj(vec![(
                "paths",
                Value::Array(vec![
                    s(&root.join("hello.txt").to_string_lossy()),
                    s(&root.join("src").to_string_lossy()),
                    s(&root.join("missing.txt").to_string_lossy()),
                ]),
            )])),
        )
        .await
        .unwrap();
    let existing = existing.as_array().unwrap();
    assert!(get_bool(&existing[0], "exists"));
    assert!(!get_bool(&existing[1], "exists"));
    assert!(!get_bool(&existing[2], "exists"));

    let too_many: Vec<Value> = (0..16).map(|_| s("x")).collect();
    let error = channel
        .call(
            "checkFilesExist",
            call_args(obj(vec![("paths", Value::Array(too_many))])),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        "File existence check supports at most 15 paths."
    );

    // resolvePath canonicalizes `..` and symlinks.
    let via_dotdot = root.join("src").join("..").join("hello.txt");
    let resolved = channel
        .call(
            "resolvePath",
            call_args(obj(vec![("path", s(&via_dotdot.to_string_lossy()))])),
        )
        .await
        .unwrap();
    let expected = fs::canonicalize(root.join("hello.txt")).unwrap();
    let expected_text = witcode_files::util::path_to_string(
        &witcode_files::util::simplify_canonical_path(expected),
    );
    assert_eq!(resolved.as_str(), Some(expected_text.as_str()));

    // Missing path errors carry ENOENT code.
    let error = channel
        .call(
            "stat",
            call_args(obj(vec![(
                "path",
                s(&root.join("nope.txt").to_string_lossy()),
            )])),
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_error(&error).name, "Error");
    assert_eq!(
        rpc_error(&error).code,
        Some(Value::String("ENOENT".to_owned()))
    );
}

#[tokio::test]
async fn text_range_and_preview_reads() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    sample_workspace(root);
    let (service, _home) = setup_service(root);
    let harness = Harness::new().await;
    let channel = register_file(&harness, service);

    let hello = root.join("hello.txt").to_string_lossy().into_owned();
    let full = channel
        .call("readTextFile", call_args(obj(vec![("path", s(&hello))])))
        .await
        .unwrap();
    assert_eq!(get_str(&full, "content"), "line1\nline2\nline3\n");
    assert_eq!(get_i64(&full, "offset"), 0);
    assert_eq!(get_i64(&full, "bytesRead"), 18);
    assert_eq!(get_i64(&full, "totalBytes"), 18);
    assert!(!get_bool(&full, "truncated"));
    assert!(!get_bool(&full, "isBinary"));

    let slice = channel
        .call(
            "readTextFile",
            call_args(obj(vec![
                ("path", s(&hello)),
                ("offset", Value::Int(6)),
                ("length", Value::Int(5)),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&slice, "content"), "line2");
    assert_eq!(get_i64(&slice, "offset"), 6);
    assert_eq!(get_i64(&slice, "bytesRead"), 5);
    assert!(get_bool(&slice, "truncated"));

    let past_eof = channel
        .call(
            "readTextFile",
            call_args(obj(vec![("path", s(&hello)), ("offset", Value::Int(100))])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&past_eof, "content"), "");
    assert_eq!(get_i64(&past_eof, "bytesRead"), 0);
    assert!(!get_bool(&past_eof, "truncated"));
    assert!(!get_bool(&past_eof, "isBinary"));

    // length 0 clamps to 1 like upstream clampReadLength.
    let one_byte = channel
        .call(
            "readTextFile",
            call_args(obj(vec![
                ("path", s(&hello)),
                ("offset", Value::Int(0)),
                ("length", Value::Int(0)),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&one_byte, "content"), "l");
    assert_eq!(get_i64(&one_byte, "bytesRead"), 1);

    let binary_path = root.join("binary.bin").to_string_lossy().into_owned();
    let binary = channel
        .call(
            "readTextFile",
            call_args(obj(vec![("path", s(&binary_path))])),
        )
        .await
        .unwrap();
    assert!(get_bool(&binary, "isBinary"));
    assert_eq!(get_str(&binary, "content"), "");
    assert_eq!(get_i64(&binary, "bytesRead"), 5);

    // readFileRange returns a top-level raw Buffer (Uint8Array fast path).
    let range = channel
        .call(
            "readFileRange",
            call_args(obj(vec![
                ("path", s(&binary_path)),
                ("offset", Value::Int(1)),
                ("length", Value::Int(10)),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(range, Value::Buffer(vec![1, 2, 3, 255]));
    let empty_range = channel
        .call(
            "readFileRange",
            call_args(obj(vec![
                ("path", s(&binary_path)),
                ("offset", Value::Int(50)),
                ("length", Value::Int(10)),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(empty_range, Value::Buffer(Vec::new()));

    // Media preview: base64 + inferred media type + size limit.
    let png_path = root.join("image.png").to_string_lossy().into_owned();
    let media = channel
        .call(
            "readMediaPreview",
            call_args(obj(vec![("path", s(&png_path))])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&media, "mediaType"), "image/png");
    assert_eq!(get_str(&media, "dataBase64"), "iVBORw==");
    assert_eq!(get_i64(&media, "totalBytes"), 4);
    let error = channel
        .call(
            "readMediaPreview",
            call_args(obj(vec![
                ("path", s(&png_path)),
                ("maxBytes", Value::Int(2)),
            ])),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        format!("File is too large to preview: {png_path}")
    );

    // Binary preview.
    let binary_preview = channel
        .call(
            "readBinaryPreview",
            call_args(obj(vec![("path", s(&binary_path))])),
        )
        .await
        .unwrap();
    assert_eq!(get_i64(&binary_preview, "totalBytes"), 5);
    assert!(!get_str(&binary_preview, "dataBase64").is_empty());

    // Directory and missing-file errors.
    let dir_error = channel
        .call(
            "readTextFile",
            call_args(obj(vec![("path", s(&root.to_string_lossy()))])),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&dir_error).message,
        format!("Path is not a file: {}", root.to_string_lossy())
    );
}

fn range_call(root: &std::path::Path, offset: usize, length: usize) -> Value {
    call_args(obj(vec![
        ("rootPath", s(&root.to_string_lossy())),
        ("offset", Value::Int(offset as i32)),
        ("length", Value::Int(length as i32)),
    ]))
}

async fn list_length(channel: &Channel, root: &std::path::Path) -> usize {
    match channel
        .call(
            "listWorkspaceFilesLength",
            call_args(obj(vec![("rootPath", s(&root.to_string_lossy()))])),
        )
        .await
        .unwrap()
    {
        Value::Int(value) => value as usize,
        Value::Float(value) => value as usize,
        other => panic!("expected number, got {other:?}"),
    }
}

async fn list_slice(
    channel: &Channel,
    root: &std::path::Path,
    offset: usize,
    length: usize,
) -> String {
    channel
        .call("listWorkspaceFilesRange", range_call(root, offset, length))
        .await
        .unwrap()
        .as_str()
        .expect("range returns string")
        .to_owned()
}

#[tokio::test]
async fn workspace_index_packed_search_and_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    sample_workspace(root);
    let (service, _home) = setup_service(root);
    let harness = Harness::new().await;
    let channel = register_file(&harness, service);

    let length = list_length(&channel, root).await;
    let packed = list_slice(&channel, root, 0, length + 50).await;
    assert_eq!(length, utf16_len(&packed));
    assert_eq!(list_slice(&channel, root, length, 10).await, "");
    assert_eq!(list_slice(&channel, root, 0, 0).await, "");
    assert_eq!(
        list_slice(&channel, root, 0, length).await,
        packed,
        "chunked range fetch reassembles the packed index"
    );
    assert_eq!(
        list_slice(&channel, root, 5, 11).await,
        packed.chars().skip(5).take(11).collect::<String>()
    );

    let entries = unpack_workspace_file_entries(&packed, &root.to_string_lossy());
    let rels: Vec<&str> = entries.iter().map(|e| e.relative_path.as_str()).collect();
    assert!(rels.contains(&"src/main.rs"));
    assert!(rels.contains(&"docs/notes/readme.md"));
    assert!(rels.contains(&".github/workflows/ci.yml"));
    assert!(rels.contains(&".gitignore"));
    assert!(rels.contains(&"中文😀.txt"));
    assert!(!rels.contains(&"node_modules/pkg/index.js"));
    assert!(!rels.contains(&"dist/app.js"));
    assert!(!rels.contains(&"logs/app.log"));
    assert!(!rels.contains(&"bin/tool.exe"));
    assert!(!rels.contains(&".witcodeignore"));
    // Hidden directory entries themselves are not candidates, but traversal
    // still includes their ordinary files.
    assert!(!rels.contains(&".github"));
    assert!(!rels.contains(&"node_modules"));
    // Upstream never auto-creates .witcodeignore.
    assert!(!root.join(".witcodeignore").exists());
    // Directories sort before files, then by relative path.
    let first_file = entries.iter().position(|e| !e.is_directory).unwrap();
    assert!(entries[..first_file].iter().all(|e| e.is_directory));
    assert!(entries[first_file..].iter().all(|e| !e.is_directory));

    // Search: file name hit.
    let found = channel
        .call(
            "searchWorkspaceFiles",
            call_args(obj(vec![
                ("rootPath", s(&root.to_string_lossy())),
                ("query", s("main")),
            ])),
        )
        .await
        .unwrap();
    let found = found.as_array().unwrap();
    assert_eq!(get_str(&found[0], "relativePath"), "src/main.rs");
    assert_eq!(get_str(&found[0], "type"), "file");

    // Search with empty query lists files first; limit works.
    let all = channel
        .call(
            "searchWorkspaceFiles",
            call_args(obj(vec![
                ("rootPath", s(&root.to_string_lossy())),
                ("query", s("")),
                ("limit", Value::Int(3)),
            ])),
        )
        .await
        .unwrap();
    let all = all.as_array().unwrap();
    assert_eq!(all.len(), 3);
    assert!(all.iter().all(|entry| get_str(entry, "type") == "file"));

    // limit 0 short-circuits to empty, invalid limit errors.
    let none = channel
        .call(
            "searchWorkspaceFiles",
            call_args(obj(vec![
                ("rootPath", s(&root.to_string_lossy())),
                ("query", s("main")),
                ("limit", Value::Int(0)),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(none, Value::Array(Vec::new()));
    let invalid = channel
        .call(
            "searchWorkspaceFiles",
            call_args(obj(vec![
                ("rootPath", s(&root.to_string_lossy())),
                ("query", s("main")),
                ("limit", s("many")),
            ])),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&invalid).message,
        "Invalid workspace file search query or limit"
    );

    // Cache behavior: a new file is invisible until refresh=true (or TTL expiry).
    // The query intentionally cannot fuzzy-match existing relative paths.
    fs::write(root.join("wxyz_new_file.txt"), "new").unwrap();
    let stale = channel
        .call(
            "searchWorkspaceFiles",
            call_args(obj(vec![
                ("rootPath", s(&root.to_string_lossy())),
                ("query", s("wxyz_new")),
            ])),
        )
        .await
        .unwrap();
    assert!(stale.as_array().unwrap().is_empty());
    let refreshed = channel
        .call(
            "searchWorkspaceFiles",
            call_args(obj(vec![
                ("rootPath", s(&root.to_string_lossy())),
                ("query", s("wxyz_new")),
                ("refresh", Value::Bool(true)),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(
        get_str(&refreshed.as_array().unwrap()[0], "name"),
        "wxyz_new_file.txt"
    );
}

#[tokio::test]
async fn workspace_ignore_read_transform_write_and_scan_effect() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join(".gitignore"), "node_modules/\nold/\n").unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    fs::create_dir_all(root.join("old")).unwrap();
    fs::write(root.join("old/file.txt"), "old").unwrap();
    let (service, _home) = setup_service(root);
    let harness = Harness::new().await;
    let channel = register_file(&harness, service);
    let root_text = root.to_string_lossy().into_owned();

    let initial = channel
        .call(
            "readWorkspaceFileSearchIgnore",
            call_args(obj(vec![("rootPath", s(&root_text))])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&initial, "source"), "template");
    let content = get_str(&initial, "content").to_owned();
    assert!(content.starts_with("node_modules/\nold/\n\n"));
    assert!(!content.contains("\nnode_modules/\n"));
    assert!(content.contains("bower_components/"));
    assert!(!root.join(".witcodeignore").exists());

    // Sync from .gitignore keeps defaults/custom section and reflects new content.
    fs::write(root.join(".gitignore"), "node_modules/\nnewdir/\n").unwrap();
    let synced = channel
        .call(
            "applyWorkspaceFileSearchIgnoreTransform",
            call_args(obj(vec![
                ("rootPath", s(&root_text)),
                ("transform", s("sync-gitignore")),
            ])),
        )
        .await
        .unwrap();
    let synced_content = get_str(&synced, "content").to_owned();
    assert!(synced_content.starts_with("node_modules/\nnewdir/\n"));
    assert!(synced_content.contains("bower_components/"));
    assert!(!synced_content.contains("old/"));

    // Invalid transform errors clearly.
    let bad = channel
        .call(
            "applyWorkspaceFileSearchIgnoreTransform",
            call_args(obj(vec![
                ("rootPath", s(&root_text)),
                ("transform", s("bogus")),
            ])),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&bad)
        .message
        .contains("Unsupported workspace file search ignore transform: bogus"));

    // Reset defaults restores bower_components etc. while preserving custom rules.
    let with_custom = synced_content.replace(
        "# 自定义规则写在下方（本行提示可删除）",
        "# 自定义规则写在下方（本行提示可删除）\ncustom-keep/\n",
    );
    let with_custom = with_custom.replace("bower_components/\n", "");
    channel
        .call(
            "writeWorkspaceFileSearchIgnore",
            call_args(obj(vec![
                ("rootPath", s(&root_text)),
                ("content", s(&with_custom)),
            ])),
        )
        .await
        .unwrap();
    assert!(root.join(".witcodeignore").exists());
    // No leftover temp files.
    let leftover_tmp: Vec<_> = fs::read_dir(root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftover_tmp.is_empty());

    let read_back = channel
        .call(
            "readWorkspaceFileSearchIgnore",
            call_args(obj(vec![("rootPath", s(&root_text))])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&read_back, "source"), "file");
    assert_eq!(get_str(&read_back, "content"), with_custom);

    let reset = channel
        .call(
            "applyWorkspaceFileSearchIgnoreTransform",
            call_args(obj(vec![
                ("rootPath", s(&root_text)),
                ("transform", s("reset-defaults")),
            ])),
        )
        .await
        .unwrap();
    let reset_content = get_str(&reset, "content");
    assert!(reset_content.contains("bower_components/"));
    assert!(reset_content.contains("custom-keep/"));
    assert!(reset_content.starts_with("node_modules/\nnewdir/\n"));

    // Saving .witcodeignore invalidates the scan cache through its fingerprint.
    let before = list_slice(&channel, root, 0, 200).await;
    assert!(before.contains("old/file.txt") || before.contains("old"));
    let ignore_with_extra = format!("{with_custom}\nold/\n");
    channel
        .call(
            "writeWorkspaceFileSearchIgnore",
            call_args(obj(vec![
                ("rootPath", s(&root_text)),
                ("content", s(&ignore_with_extra)),
            ])),
        )
        .await
        .unwrap();
    let after_len = list_length(&channel, root).await;
    let after = list_slice(&channel, root, 0, after_len).await;
    assert!(after.contains("src/main.rs"));
    assert!(!after.contains("old/file.txt"));
}

#[tokio::test]
async fn design_source_read_write_conflict_and_serialization() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (service, _home) = setup_service(root);
    let harness = Harness::new().await;
    let channel = register_file(&harness, service);

    let html = root.join("page.html");
    fs::write(&html, "<h1>v1</h1>").unwrap();
    let html_text = html.to_string_lossy().into_owned();

    let read = channel
        .call(
            "readDesignSourceFile",
            call_args(obj(vec![("path", s(&html_text))])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&read, "content"), "<h1>v1</h1>");

    // Stale expectedContent returns written=false and does not overwrite.
    let conflict = channel
        .call(
            "writeDesignSourceFile",
            call_args(obj(vec![
                ("path", s(&html_text)),
                ("expectedContent", s("<h1>stale</h1>")),
                ("content", s("<h1>v2</h1>")),
            ])),
        )
        .await
        .unwrap();
    assert!(!get_bool(&conflict, "written"));
    assert_eq!(fs::read_to_string(&html).unwrap(), "<h1>v1</h1>");

    // Concurrent writes with same expected content serialize: exactly one wins.
    let first = channel.call(
        "writeDesignSourceFile",
        call_args(obj(vec![
            ("path", s(&html_text)),
            ("expectedContent", s("<h1>v1</h1>")),
            ("content", s("<h1>A</h1>")),
        ])),
    );
    let second = channel.call(
        "writeDesignSourceFile",
        call_args(obj(vec![
            ("path", s(&html_text)),
            ("expectedContent", s("<h1>v1</h1>")),
            ("content", s("<h1>B</h1>")),
        ])),
    );
    let (first, second) = tokio::join!(first, second);
    let written = [
        get_bool(&first.unwrap(), "written"),
        get_bool(&second.unwrap(), "written"),
    ];
    assert_eq!(written.iter().filter(|value| **value).count(), 1);
    let final_content = fs::read_to_string(&html).unwrap();
    assert!(final_content == "<h1>A</h1>" || final_content == "<h1>B</h1>");

    // Non-HTML and invalid UTF-8 are rejected.
    let txt = root.join("note.txt");
    fs::write(&txt, "hello").unwrap();
    let error = channel
        .call(
            "readDesignSourceFile",
            call_args(obj(vec![("path", s(&txt.to_string_lossy()))])),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Design source must be an HTML file"));
    let bad_utf8 = root.join("bad.htm");
    fs::write(&bad_utf8, [0xff, 0xfe, 0x00]).unwrap();
    let error = channel
        .call(
            "readDesignSourceFile",
            call_args(obj(vec![("path", s(&bad_utf8.to_string_lossy()))])),
        )
        .await
        .unwrap_err();
    assert!(rpc_error(&error)
        .message
        .contains("Design source is not valid UTF-8"));
}

#[tokio::test]
async fn workspace_creation_and_path_escape_rejection() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (service, home) = setup_service(root);
    let harness = Harness::new().await;
    let channel = register_file(&harness, service);

    let default_ws = channel
        .call("createDefaultWorkspace", args(vec![]))
        .await
        .unwrap();
    let default_path = std::path::PathBuf::from(get_str(&default_ws, "path"));
    assert_eq!(default_path, home.join("WitCodeProject"));
    assert!(default_path.is_dir());

    let scratch = channel
        .call(
            "createScratchWorkspace",
            call_args(obj(vec![("name", s("  My Project  "))])),
        )
        .await
        .unwrap();
    assert_eq!(
        std::path::PathBuf::from(get_str(&scratch, "path")),
        home.join("WitCodeProject").join("My Project")
    );
    assert!(home.join("WitCodeProject").join("My Project").is_dir());
    // Idempotent on existing directory.
    let again = channel
        .call(
            "createScratchWorkspace",
            call_args(obj(vec![("name", s("My Project"))])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&again, "path"), get_str(&scratch, "path"));

    // Path traversal / separators are rejected.
    for bad_name in ["../escape", "a/b", "a\\b", "..", ".", "   "] {
        let error = channel
            .call(
                "createScratchWorkspace",
                call_args(obj(vec![("name", s(bad_name))])),
            )
            .await
            .unwrap_err();
        assert_eq!(rpc_error(&error).name, "Error");
    }
    assert!(!home.join("escape").exists());

    // Conversation workspace creation reports `created` once and is idempotent.
    let conversation = channel
        .call("ensureConversationWorkspace", args(vec![]))
        .await
        .unwrap();
    let conversation_path = std::path::PathBuf::from(get_str(&conversation, "path"));
    assert_eq!(
        conversation_path,
        root.join("data")
            .join(".witcode")
            .join("workspace")
            .join("default")
    );
    assert!(get_bool(&conversation, "created"));
    assert_eq!(get_str(&conversation, "workspacePurpose"), "conversation");
    assert!(conversation_path.is_dir());
    let conversation_again = channel
        .call("ensureConversationWorkspace", args(vec![]))
        .await
        .unwrap();
    assert!(!get_bool(&conversation_again, "created"));
}

#[tokio::test]
async fn unknown_methods_and_events_return_upstream_errors() {
    let temp = tempfile::tempdir().unwrap();
    let (service, _home) = setup_service(temp.path());
    let harness = Harness::new().await;
    let channel = register_file(&harness, Arc::clone(&service));

    // Methods outside the v4.2.0 fileService contract are not invented.
    for method in ["writeFile", "delete", "rename", "copy", "move", "grep"] {
        let error = channel.call(method, args(vec![])).await.unwrap_err();
        assert_eq!(
            rpc_error(&error).message,
            format!("Method not found: {method}")
        );
    }

    // Event errors are surfaced on the server side (the client channel turns
    // failed listens into an EventError notification rather than a rejected call).
    let listen_error = witcode_rpc::ServerChannel::<String>::listen(
        &*service,
        Arc::new("ctx".to_owned()),
        "onDidChange",
        Value::Undefined,
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event must fail");
    assert_eq!(
        rpc_error(&listen_error).message,
        "Event not found: onDidChange"
    );
}

fn create_directory_link(link: &std::path::Path, target: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .expect("spawn mklink");
        assert!(status.success(), "mklink /J must succeed for test fixture");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).unwrap();
    }
}

#[tokio::test]
async fn directory_symlink_or_junction_is_reported_but_not_traversed_by_workspace_scan() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let workspace = root.join("ws");
    let external = root.join("external");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&external).unwrap();
    fs::write(external.join("outside_secret.txt"), "outside").unwrap();
    let link = workspace.join("linked");
    create_directory_link(&link, &external);

    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let service = Arc::new(FileService::with_options(FileServiceOptions {
        home_dir: Some(home),
        paths: Some(WitcodePaths::with_base_dir(root.join("data"))),
        ..FileServiceOptions::default()
    }));
    let harness = Harness::new().await;
    let channel = register_file(&harness, service);

    // readdir follows the link for type classification and flags isSymbolicLink.
    let entries = channel
        .call(
            "readdir",
            call_args(obj(vec![
                ("path", s(&workspace.to_string_lossy())),
                ("includeHidden", Value::Bool(true)),
            ])),
        )
        .await
        .unwrap();
    let linked_entry = entries
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| get_str(entry, "name") == "linked")
        .expect("linked entry present");
    assert_eq!(get_str(linked_entry, "type"), "directory");
    assert!(get_bool(linked_entry, "isSymbolicLink"));

    // The workspace index lists the link itself but never descends into it, so
    // files outside the workspace are not enumerated and cycles are impossible.
    let length = list_length(&channel, &workspace).await;
    let packed = list_slice(&channel, &workspace, 0, length).await;
    let entries = unpack_workspace_file_entries(&packed, &workspace.to_string_lossy());
    let rels: Vec<&str> = entries.iter().map(|e| e.relative_path.as_str()).collect();
    assert_eq!(rels, vec!["linked"]);
    assert!(entries[0].is_directory);

    // Only the link handle is removed; the external target stays untouched.
    #[cfg(windows)]
    {
        fs::remove_dir(&link).unwrap();
    }
    #[cfg(unix)]
    {
        fs::remove_file(&link).unwrap();
    }
    assert!(external.join("outside_secret.txt").exists());
}

#[test]
fn helper_entry_constructor_is_public() {
    // Keep WorkspaceFileEntry re-export exercised in integration tests.
    let entry = WorkspaceFileEntry {
        name: "a".to_owned(),
        path: "/a".to_owned(),
        relative_path: "a".to_owned(),
        is_directory: false,
    };
    assert_eq!(entry.type_str(), "file");
}
