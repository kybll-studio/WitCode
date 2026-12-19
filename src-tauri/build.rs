fn main() {
    build_browser_import_helper();
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "witcode_rpc_open",
            "witcode_rpc_send",
            "witcode_rpc_close",
            "witcode_platform_call",
            "witcode_platform_subscribe",
            "witcode_platform_unsubscribe",
            "witcode_platform_respond",
            "witcode_hub_peer_connect",
            "witcode_hub_peer_disconnect",
            "witcode_hub_peer_respond",
            "witcode_hub_peer_status",
            "witcode_sandbox_owner",
            "witcode_sandbox_register_content",
            "witcode_sandbox_release_content",
        ]),
    ))
    .expect("failed to run tauri-build");
}

/// Compiles the C# App-Bound import helper with the Windows SDK `csc.exe` so the bundled resource
/// exists in fresh clones. Missing compiler (e.g. non-Windows CI) only disables helper-backed v20
/// import; it never breaks the rest of the build. The app reports an explicit error at runtime.
#[cfg(windows)]
fn build_browser_import_helper() {
    use std::path::PathBuf;
    use std::process::Command;

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("native")
        .join("windows-browser-import-helper");
    println!(
        "cargo:rerun-if-changed={}",
        root.join("Program.cs").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        root.join("app.manifest").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        root.join("AssemblyInfo.cs").display()
    );

    let windir = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
    let csc = PathBuf::from(windir)
        .join("Microsoft.NET")
        .join("Framework64")
        .join("v4.0.30319")
        .join("csc.exe");
    if !csc.is_file() {
        println!("cargo:warning=browser import helper skipped: csc.exe not found");
        return;
    }
    let out_dir = root.join("dist");
    if std::fs::create_dir_all(&out_dir).is_err() {
        println!("cargo:warning=browser import helper skipped: cannot create dist dir");
        return;
    }
    let exe = out_dir.join("witcode-browser-import-helper.exe");
    let numerics = csc.parent().unwrap().join("System.Numerics.dll");
    let result = Command::new(&csc)
        .arg("/nologo")
        .arg("/target:exe")
        .arg("/platform:x64")
        .arg("/optimize+")
        .arg(format!(
            "/win32manifest:{}",
            root.join("app.manifest").display()
        ))
        .arg(format!("/out:{}", exe.display()))
        .arg(format!("/r:{}", numerics.display()))
        .arg(root.join("Program.cs"))
        .arg(root.join("AssemblyInfo.cs"))
        .output();
    match result {
        Ok(output) if output.status.success() => {}
        _ => println!(
            "cargo:warning=browser import helper build failed; v20 cookie import will be unavailable"
        ),
    }
}

#[cfg(not(windows))]
fn build_browser_import_helper() {}
