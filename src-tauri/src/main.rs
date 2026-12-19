#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Velopack 必须是启动后的第一件事：处理安装/更新钩子，并在下次启动时
    // 自动应用后台已下载的更新（auto_apply 默认开启）。
    velopack::VelopackApp::build().run();
    witcode_desktop_lib::run()
}
