mod cli;
mod desktop;
mod files;
mod model;
mod monitor;
mod rules;
mod store;
mod ui;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use std::path::PathBuf;

fn app_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("DOWNLOAD_REVIEW_HOME") {
        return Ok(dir.into());
    }
    let exe = std::env::current_exe()?;
    Ok(exe.parent().context("找不到程序目录")?.to_path_buf())
}

pub fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let home = app_dir()?;
    match args.first().and_then(|arg| arg.to_str()) {
        None | Some("--tray") => ui::run(&home, !args.is_empty()),
        _ => cli::run(&home, &args),
    }
}

pub fn desktop_main() -> Result<()> {
    ui::run(
        &app_dir()?,
        std::env::args_os().skip(1).any(|arg| arg == "--tray"),
    )
}
