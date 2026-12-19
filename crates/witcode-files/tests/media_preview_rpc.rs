mod common;

use std::fs;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use common::{args, call_args, get_i64, get_str, obj, rpc_error, s, Harness};
use witcode_files::file_service::register_file_service;
use witcode_files::media_preview::register_media_preview_service;
use witcode_files::{
    build_local_media_preview_url, register_all, FileService, FileServiceOptions,
    FileWatcherService, LocalMediaPreviewPathRegistry, MediaPreviewPlatform, MediaPreviewService,
    MediaPreviewServiceOptions, RegistryMediaPreviewPlatform, TerminalService,
};
use witcode_rpc::Value;

fn build_file_service(root: &std::path::Path) -> FileService {
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    FileService::with_options(FileServiceOptions {
        home_dir: Some(home),
        ..FileServiceOptions::default()
    })
}

async fn register_media(
    harness: &Harness,
    service: Arc<MediaPreviewService>,
    file_service: Arc<FileService>,
) -> witcode_rpc::Channel {
    register_file_service(&harness.server, file_service);
    register_media_preview_service(&harness.server, service);
    harness.channel("media-preview")
}

#[tokio::test]
async fn prepare_inline_audio_and_video_validation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let audio_path = root.join("clip.mp3");
    let payload = b"ID3fake-audio-bytes";
    fs::write(&audio_path, payload).unwrap();
    let video_path = root.join("movie.mp4");
    fs::write(&video_path, b"fake-video").unwrap();
    let audio_text = audio_path.to_string_lossy().into_owned();

    let file_service = Arc::new(build_file_service(root));
    let harness = Harness::new().await;
    let media = Arc::new(MediaPreviewService::new((*file_service).clone()));
    let channel = register_media(&harness, media, file_service).await;

    let prepared = channel
        .call(
            "prepare",
            call_args(obj(vec![
                ("path", s(&audio_text)),
                ("expectedKind", s("audio")),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&prepared, "kind"), "inline");
    assert_eq!(get_str(&prepared, "mediaType"), "audio/mpeg");
    assert_eq!(get_str(&prepared, "path"), audio_text);
    assert_eq!(get_i64(&prepared, "size"), payload.len() as i64);
    assert_eq!(
        get_str(&prepared, "dataBase64"),
        BASE64_STANDARD.encode(payload)
    );

    // Video has its own MIME type and only matches expectedKind=video.
    let video = channel
        .call(
            "prepare",
            call_args(obj(vec![
                ("path", s(&video_path.to_string_lossy())),
                ("expectedKind", s("video")),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&video, "mediaType"), "video/mp4");
    let wrong_kind = channel
        .call(
            "prepare",
            call_args(obj(vec![
                ("path", s(&video_path.to_string_lossy())),
                ("expectedKind", s("audio")),
            ])),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&wrong_kind).message,
        format!(
            "Unsupported media preview format: {}",
            video_path.to_string_lossy()
        )
    );

    // Unsupported extension and directories are rejected with upstream messages.
    let text_path = root.join("notes.txt");
    fs::write(&text_path, "not media").unwrap();
    let unsupported = channel
        .call(
            "prepare",
            call_args(obj(vec![
                ("path", s(&text_path.to_string_lossy())),
                ("expectedKind", s("audio")),
            ])),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&unsupported).message,
        format!(
            "Unsupported media preview format: {}",
            text_path.to_string_lossy()
        )
    );
    let dir_path = root.join("folder.mp3");
    fs::create_dir_all(&dir_path).unwrap();
    let not_media = channel
        .call(
            "prepare",
            call_args(obj(vec![
                ("path", s(&dir_path.to_string_lossy())),
                ("expectedKind", s("audio")),
            ])),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&not_media).message,
        format!("Path is not a media file: {}", dir_path.to_string_lossy())
    );
    let missing = channel
        .call(
            "prepare",
            call_args(obj(vec![
                ("path", s(&root.join("missing.mp3").to_string_lossy())),
                ("expectedKind", s("audio")),
            ])),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&missing).code,
        Some(Value::String("ENOENT".to_owned()))
    );
}

#[tokio::test]
async fn inline_max_bytes_and_optional_remote_methods_error_clearly() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let large_path = root.join("large.wav");
    fs::write(&large_path, [1u8; 16]).unwrap();

    let file_service = Arc::new(build_file_service(root));
    let harness = Harness::new().await;
    let media = Arc::new(MediaPreviewService::with_options(
        (*file_service).clone(),
        MediaPreviewServiceOptions {
            inline_max_bytes: 8,
            platform: None,
        },
    ));
    let channel = register_media(&harness, media, file_service).await;

    let error = channel
        .call(
            "prepare",
            call_args(obj(vec![
                ("path", s(&large_path.to_string_lossy())),
                ("expectedKind", s("audio")),
            ])),
        )
        .await
        .unwrap_err();
    assert_eq!(
        rpc_error(&error).message,
        format!(
            "Media file is too large for inline preview: {}",
            large_path.to_string_lossy()
        )
    );

    // Optional remote-proxy endpoints return structured platform-layer errors.
    for (method, params) in [
        (
            "refreshPlaybackUrl",
            obj(vec![("previewId", s("preview-1"))]),
        ),
        ("release", obj(vec![("previewId", s("preview-1"))])),
    ] {
        let error = channel.call(method, call_args(params)).await.unwrap_err();
        let rpc = rpc_error(&error);
        assert_eq!(rpc.name, "NotSupported");
        assert_eq!(rpc.code, Some(Value::String("E_NOT_SUPPORTED".to_owned())));
        assert_eq!(
            rpc.kind,
            Some(Value::String("platform-unavailable".to_owned()))
        );
        assert!(rpc.message.contains(method));
        assert!(rpc.message.contains("platform layer"));
    }

    // Missing previewId is still an invalid-params error.
    let invalid = channel
        .call("release", call_args(obj(vec![])))
        .await
        .unwrap_err();
    assert!(rpc_error(&invalid).message.contains("previewId"));

    let unknown = channel.call("transcode", args(vec![])).await.unwrap_err();
    assert_eq!(rpc_error(&unknown).message, "Method not found: transcode");
}

struct TestPlatform {
    registry: Arc<LocalMediaPreviewPathRegistry>,
}

impl TestPlatform {
    fn new() -> Self {
        Self {
            registry: Arc::new(LocalMediaPreviewPathRegistry::new()),
        }
    }
}

impl MediaPreviewPlatform for TestPlatform {
    fn authorize_local_media_preview_path(&self, path: &str) -> Result<String, witcode_rpc::Error> {
        self.registry.authorize(path)
    }

    fn create_local_media_preview_url(&self, canonical_path: &str) -> String {
        build_local_media_preview_url(canonical_path)
    }
}

#[tokio::test]
async fn local_url_platform_authorizes_canonical_path_and_builds_url() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let media_path = root.join("my song.ogg");
    fs::write(&media_path, b"OggS-fake").unwrap();
    let media_text = media_path.to_string_lossy().into_owned();

    let file_service = Arc::new(build_file_service(root));
    let platform = Arc::new(TestPlatform::new());
    let harness = Harness::new().await;
    let media = Arc::new(MediaPreviewService::with_options(
        (*file_service).clone(),
        MediaPreviewServiceOptions {
            inline_max_bytes: 8 * 1024 * 1024,
            platform: Some(platform.clone()),
        },
    ));
    let channel = register_media(&harness, media, file_service).await;

    let prepared = channel
        .call(
            "prepare",
            call_args(obj(vec![
                ("path", s(&media_text)),
                ("expectedKind", s("audio")),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&prepared, "kind"), "local-url");
    assert_eq!(get_str(&prepared, "mediaType"), "audio/ogg");
    assert_eq!(get_i64(&prepared, "size"), 9);
    let canonical = get_str(&prepared, "path").to_owned();
    let expected_canonical = witcode_files::util::path_to_string(
        &witcode_files::util::simplify_canonical_path(fs::canonicalize(&media_path).unwrap()),
    );
    assert_eq!(canonical, expected_canonical);
    let url = get_str(&prepared, "url").to_owned();
    assert_eq!(url, build_local_media_preview_url(&canonical));
    assert!(url.starts_with("witcode-media://local/preview?path="));
    assert!(
        prepared.get("dataBase64").is_none(),
        "local-url must not inline bytes"
    );
    assert!(platform.registry.is_authorized(&canonical));
    assert!(!platform
        .registry
        .is_authorized(&root.join("other.ogg").to_string_lossy()));
}

#[tokio::test]
async fn registry_platform_provider_and_register_all_channel_names() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let media_path = root.join("voice.flac");
    fs::write(&media_path, b"fLaC").unwrap();

    let file_service = Arc::new(build_file_service(root));
    let watcher = Arc::new(FileWatcherService::new());
    let terminal = Arc::new(TerminalService::new());
    let registry = Arc::new(LocalMediaPreviewPathRegistry::new());
    let platform = Arc::new(RegistryMediaPreviewPlatform::new(Arc::clone(&registry)));
    let media = Arc::new(MediaPreviewService::with_options(
        (*file_service).clone(),
        MediaPreviewServiceOptions {
            inline_max_bytes: 1024,
            platform: Some(platform),
        },
    ));
    let harness = Harness::new().await;
    register_all(
        &harness.server,
        Arc::clone(&file_service),
        Arc::clone(&watcher),
        Arc::clone(&terminal),
        Arc::clone(&media),
    );

    // All four canonical channel names are live.
    let file_channel = harness.channel("file");
    let stat = file_channel
        .call(
            "stat",
            call_args(obj(vec![("path", s(&media_path.to_string_lossy()))])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&stat, "type"), "file");

    let media_channel = harness.channel("media-preview");
    let prepared = media_channel
        .call(
            "prepare",
            call_args(obj(vec![
                ("path", s(&media_path.to_string_lossy())),
                ("expectedKind", s("audio")),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&prepared, "kind"), "local-url");
    assert_eq!(get_str(&prepared, "mediaType"), "audio/flac");
    assert!(registry.is_authorized(get_str(&prepared, "path")));

    let watcher_channel = harness.channel("file-watcher");
    assert_eq!(
        watcher_channel
            .call("disposeAll", args(vec![]))
            .await
            .unwrap(),
        Value::Undefined
    );

    let terminal_channel = harness.channel("terminal");
    let listed = terminal_channel
        .call(
            "listTerminalIdsUnderPath",
            call_args(obj(vec![("path", s(&root.to_string_lossy()))])),
        )
        .await
        .unwrap();
    assert_eq!(listed, Value::Array(Vec::new()));
}
