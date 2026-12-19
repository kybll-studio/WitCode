#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! WitCode uninstaller: launcher (GUI/silent/UAC) and `%TEMP%` copy worker.

use witcode_installer::args::{parse_uninstall_args, UninstallCommand, UNINSTALL_USAGE};
use witcode_installer::ui;
use witcode_installer::uninstall;

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    match parse_uninstall_args(&args) {
        Err(err) => {
            eprintln!("参数错误：{err}\n\n{UNINSTALL_USAGE}");
            2
        }
        Ok(UninstallCommand::Help) => {
            println!("{UNINSTALL_USAGE}");
            0
        }
        Ok(UninstallCommand::Gui) => ui::uninstall::run_launcher_gui(),
        Ok(UninstallCommand::Silent) => uninstall::run_launcher(true, &|_msg| {}),
        Ok(UninstallCommand::FromTemp(temp_args)) => {
            if temp_args.silent {
                uninstall::run_silent_temp(&temp_args)
            } else {
                ui::uninstall::run_temp_gui(&temp_args)
            }
        }
    }
}
