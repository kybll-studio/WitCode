//! Native dialogs invoked from Rust only (no JS plugin commands are exposed by capabilities).

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, FilePath, MessageDialogButtons, MessageDialogKind};

use crate::platform::open::ExecutableConfirmCopy;

fn main_window(app: &AppHandle) -> Option<tauri::WebviewWindow> {
    app.get_webview_window("main")
}

pub(crate) fn file_path_to_string(path: FilePath) -> Result<String, String> {
    let path = path
        .into_path()
        .map_err(|error| format!("failed to resolve selected path: {error}"))?;
    path.into_os_string()
        .into_string()
        .map_err(|_| "selected path is not valid UTF-8".to_owned())
}

pub(crate) async fn wait_for_dialog<T: Send + 'static>(
    receiver: std::sync::mpsc::Receiver<T>,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || receiver.recv())
        .await
        .map_err(|error| format!("native dialog wait failed: {error}"))?
        .map_err(|_| "native dialog closed without a result".to_owned())
}

pub async fn select_directory(app: &AppHandle) -> Result<Value, String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Option<String>, String>>(1);
    let mut builder = app.dialog().file();
    if let Some(window) = main_window(app) {
        builder = builder.set_parent(&window);
    }
    builder.pick_folder(move |path| {
        let result = match path {
            Some(path) => file_path_to_string(path).map(Some),
            None => Ok(None),
        };
        let _ = tx.send(result);
    });
    let selected = wait_for_dialog(rx).await??;
    Ok(selected.map_or(Value::Null, Value::String))
}

pub async fn select_directories(app: &AppHandle) -> Result<Value, String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Vec<String>, String>>(1);
    let mut builder = app.dialog().file();
    if let Some(window) = main_window(app) {
        builder = builder.set_parent(&window);
    }
    builder.pick_folders(move |paths| {
        let result = match paths {
            Some(paths) => paths
                .into_iter()
                .map(file_path_to_string)
                .collect::<Result<Vec<String>, String>>(),
            None => Ok(Vec::new()),
        };
        let _ = tx.send(result);
    });
    Ok(json!(wait_for_dialog(rx).await??))
}

pub async fn select_file(app: &AppHandle) -> Result<Value, String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Option<String>, String>>(1);
    let mut builder = app.dialog().file();
    if let Some(window) = main_window(app) {
        builder = builder.set_parent(&window);
    }
    builder.pick_file(move |path| {
        let result = match path {
            Some(path) => file_path_to_string(path).map(Some),
            None => Ok(None),
        };
        let _ = tx.send(result);
    });
    let selected = wait_for_dialog(rx).await??;
    Ok(selected.map_or(Value::Null, Value::String))
}

pub async fn select_files(app: &AppHandle) -> Result<Value, String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Vec<String>, String>>(1);
    let mut builder = app.dialog().file();
    if let Some(window) = main_window(app) {
        builder = builder.set_parent(&window);
    }
    builder.pick_files(move |paths| {
        let result = match paths {
            Some(paths) => paths
                .into_iter()
                .map(file_path_to_string)
                .collect::<Result<Vec<String>, String>>(),
            None => Ok(Vec::new()),
        };
        let _ = tx.send(result);
    });
    Ok(json!(wait_for_dialog(rx).await??))
}

#[cfg(target_os = "windows")]
#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(
        hwnd: *mut std::ffi::c_void,
        text: *const u16,
        caption: *const u16,
        utype: u32,
    ) -> i32;
}

/// Native Windows confirmation with Cancel as the default button (Enter/Esc cancel), matching
/// the upstream safety default.
#[cfg(target_os = "windows")]
pub(crate) fn show_windows_confirmation(
    parent: *mut std::ffi::c_void,
    message: &str,
    title: &str,
) -> Result<bool, String> {
    const MB_OKCANCEL: u32 = 0x1;
    const MB_ICONWARNING: u32 = 0x30;
    const MB_DEFBUTTON2: u32 = 0x100;
    const MB_SETFOREGROUND: u32 = 0x10000;
    const MB_TOPMOST: u32 = 0x40000;
    const IDOK: i32 = 1;

    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let caption: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let mut flags = MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2 | MB_SETFOREGROUND;
    if parent.is_null() {
        flags |= MB_TOPMOST;
    }
    // SAFETY: both strings are NUL-terminated UTF-16 buffers alive for the call, and `parent`
    // is null or the live main-window HWND obtained from Tauri.
    let result = unsafe { MessageBoxW(parent, text.as_ptr(), caption.as_ptr(), flags) };
    match result {
        IDOK => Ok(true),
        0 => Err("failed to show executable confirmation dialog".to_owned()),
        _ => Ok(false),
    }
}

/// Native warning dialog shown before opening an executable-like file with the default app.
#[cfg(target_os = "windows")]
pub async fn confirm_executable_open(
    app: &AppHandle,
    copy: &ExecutableConfirmCopy,
) -> Result<bool, String> {
    let message = format!("{}\n\n{}", copy.message, copy.detail);
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let parent = main_window(&handle)
            .and_then(|window| window.hwnd().ok())
            .map_or(std::ptr::null_mut(), |hwnd| hwnd.0);
        show_windows_confirmation(parent, &message, "WitCode")
    })
    .await
    .map_err(|error| format!("native confirmation dialog wait failed: {error}"))?
}

/// Native warning dialog shown before opening an executable-like file with the default app.
#[cfg(not(target_os = "windows"))]
pub async fn confirm_executable_open(
    app: &AppHandle,
    copy: &ExecutableConfirmCopy,
) -> Result<bool, String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let message = format!("{}\n\n{}", copy.message, copy.detail);
    let mut builder = app
        .dialog()
        .message(message)
        .title("WitCode")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            copy.open_label.to_owned(),
            copy.cancel_label.to_owned(),
        ));
    if let Some(window) = main_window(app) {
        builder = builder.parent(&window);
    }
    builder.show(move |confirmed| {
        let _ = tx.send(confirmed);
    });
    wait_for_dialog(rx).await
}

/// Native destructive-action confirmation with Cancel as the default and fail-closed result.
/// Windows uses `MB_DEFBUTTON2`; other platforms return `false` on dismissal/error.
pub async fn confirm_destructive_action(
    app: &AppHandle,
    title: &str,
    message: &str,
    #[cfg_attr(target_os = "windows", allow(unused_variables))] confirm_label: &str,
    #[cfg_attr(target_os = "windows", allow(unused_variables))] cancel_label: &str,
) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        let handle = app.clone();
        let full_message = message.to_owned();
        let caption = title.to_owned();
        tauri::async_runtime::spawn_blocking(move || {
            let parent = main_window(&handle)
                .and_then(|window| window.hwnd().ok())
                .map_or(std::ptr::null_mut(), |hwnd| hwnd.0);
            show_windows_confirmation(parent, &full_message, &caption)
        })
        .await
        .map_err(|error| format!("native confirmation dialog wait failed: {error}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let mut builder = app
            .dialog()
            .message(message.to_owned())
            .title(title.to_owned())
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                confirm_label.to_owned(),
                cancel_label.to_owned(),
            ));
        if let Some(window) = main_window(app) {
            builder = builder.parent(&window);
        }
        builder.show(move |confirmed| {
            let _ = tx.send(confirmed);
        });
        wait_for_dialog(rx).await
    }
}

/// Native About dialog exposing the shell's real package version.
pub async fn show_about_dialog(app: &AppHandle, version: &str, locale: &str) -> Result<(), String> {
    let zh = locale == "zh-CN";
    let message = if zh {
        format!("WitCode Desktop App\n版本 {version}\n杭州空雨不流泪个人工作室 KYBLL .Inc")
    } else {
        format!("WitCode Desktop App\nVersion {version}\n杭州空雨不流泪个人工作室 KYBLL .Inc")
    };
    let ok_label = if zh { "确定" } else { "OK" };
    let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let mut builder = app
        .dialog()
        .message(message)
        .title("WitCode")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCustom(ok_label.to_owned()));
    if let Some(window) = main_window(app) {
        builder = builder.parent(&window);
    }
    builder.show(move |_| {
        let _ = tx.send(true);
    });
    let _ = wait_for_dialog(rx).await?;
    Ok(())
}

struct WorkspaceConfirmCopy {
    title: &'static str,
    message: &'static str,
    detail_prefix: &'static str,
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    open_label: &'static str,
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    cancel_label: &'static str,
}

fn workspace_confirm_copy(locale: &str) -> WorkspaceConfirmCopy {
    if locale == "zh-CN" {
        WorkspaceConfirmCopy {
            title: "打开外部 WitCode 链接？",
            message: "是否在 WitCode 中打开此文件夹？",
            detail_prefix: "只打开你信任来源的文件夹。项目设置可能影响 agent runtime。",
            open_label: "打开文件夹",
            cancel_label: "取消",
        }
    } else {
        WorkspaceConfirmCopy {
            title: "Open external WitCode link?",
            message: "Open this folder in WitCode?",
            detail_prefix:
                "Only open folders from sources you trust. Project settings may affect the agent runtime.",
            open_label: "Open folder",
            cancel_label: "Cancel",
        }
    }
}

/// Native confirmation shown before opening a workspace directory coming from an external
/// `witcode://workspace/open` deep link. Cancel is the safe default.
pub async fn confirm_external_workspace_open(
    app: &AppHandle,
    locale: &str,
    path: &str,
) -> Result<bool, String> {
    let copy = workspace_confirm_copy(locale);
    let full_message = format!("{}\n\n{path}\n\n{}", copy.message, copy.detail_prefix);
    #[cfg(target_os = "windows")]
    {
        let handle = app.clone();
        let title = copy.title.to_owned();
        tauri::async_runtime::spawn_blocking(move || {
            let parent = main_window(&handle)
                .and_then(|window| window.hwnd().ok())
                .map_or(std::ptr::null_mut(), |hwnd| hwnd.0);
            show_windows_confirmation(parent, &full_message, &title)
        })
        .await
        .map_err(|error| format!("native confirmation dialog wait failed: {error}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let mut builder = app
            .dialog()
            .message(full_message)
            .title(copy.title)
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                copy.open_label.to_owned(),
                copy.cancel_label.to_owned(),
            ));
        if let Some(window) = main_window(app) {
            builder = builder.parent(&window);
        }
        builder.show(move |confirmed| {
            let _ = tx.send(confirmed);
        });
        wait_for_dialog(rx).await
    }
}
