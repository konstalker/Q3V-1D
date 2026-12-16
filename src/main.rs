//! Q3V#1D launcher entry point.
//!
//! Modes (first CLI argument):
//! * *(none)* — normal GUI launch: background update check, then the
//!   main button launches the game or runs the update.
//! * `upd` — GUI launch that immediately opens the terminal and
//!   starts autoupdate (also runs the update check, like the Python
//!   `launch.pyw upd`).
//! * `first-launch` (alias `flaunch`) — GUI first-run bootstrap:
//!   base files + autoupdate in the terminal.
//! * `demowrite` — headless: write `batchconvert.cfg` and launch.
//! * `download <conf.dconf> [skip]` — headless .dconf install.
//! * `update <mod>` — headless single-mod install/update.
//! * `check` — headless: print mods that need an update.
//! * `--help` — usage.

use q3v1d::config::{new_cancel_token, Config};
use q3v1d::download_cache::DownloadCache;
use q3v1d::error::Result;
use q3v1d::upd::Services;
use std::sync::Arc;

const USAGE: &str = "\
Q3V#1D launcher
Usage:
  q3v1d-launcher              GUI (check updates, then Launch/Update)
  q3v1d-launcher upd          GUI + autoupdate in terminal
  q3v1d-launcher first-launch GUI first-run bootstrap (base + mods)
  q3v1d-launcher demowrite    write batchconvert.cfg and launch game
  q3v1d-launcher download <file.dconf> [skip]
  q3v1d-launcher update <mod>
  q3v1d-launcher check        list mods needing an update
";

#[derive(Clone, Copy, PartialEq)]
enum GuiMode {
    Normal,
    Upd,
    FirstLaunch,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(|s| s.as_str()).unwrap_or("");

    if mode == "--help" || mode == "-h" || mode == "help" {
        print!("{USAGE}");
        return;
    }

    let config = match Config::load() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("Q3V#1D: failed to load config: {e}");
            eprintln!(
                "(expected mod_tree/branch.txt in ./, next to the executable, or in ../engines)"
            );
            std::process::exit(1);
        }
    };

    let code = match mode {
        "demowrite" => run_cli(|| q3v1d::demowrite::demowrite(&config).map(|_| ())),
        "download" => {
            let Some(conf) = args.get(1) else {
                eprintln!("download: missing <file.dconf>\n{USAGE}");
                std::process::exit(2);
            };
            let skip = args.get(2).map(|s| s == "skip").unwrap_or(false);
            let conf = conf.clone();
            run_cli(|| cli_download(&config, &conf, skip))
        }
        "update" => {
            let Some(mod_name) = args.get(1) else {
                eprintln!("update: missing <mod>\n{USAGE}");
                std::process::exit(2);
            };
            let mod_name = mod_name.clone();
            run_cli(|| cli_update(&config, &mod_name))
        }
        "check" => run_cli(|| cli_check(&config)),
        "upd" => run_gui(config, GuiMode::Upd),
        "first-launch" | "flaunch" => run_gui(config, GuiMode::FirstLaunch),
        _ => run_gui(config, GuiMode::Normal),
    };
    std::process::exit(code);
}

fn run_cli<F: FnOnce() -> Result<()>>(f: F) -> i32 {
    match f() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn cli_download(config: &Config, conf: &str, skip: bool) -> Result<()> {
    let cache = DownloadCache::new(config.cache_dir())?;
    let cancel = new_cancel_token();
    let installed = q3v1d::download_tools::download(
        &cache,
        config,
        std::path::Path::new(conf),
        skip,
        None,
        None,
        &cancel,
        None,
    )?;
    println!("{installed:?}");
    Ok(())
}

fn cli_update(config: &Config, mod_name: &str) -> Result<()> {
    let services = Services::new(Arc::new(config.clone()))?;
    let cancel = new_cancel_token();
    let restart = services.update(mod_name, false, None, None, &cancel, None)?;
    if restart {
        restart_after_scripts_update(config);
    }
    Ok(())
}

fn cli_check(config: &Config) -> Result<()> {
    let services = Services::new(Arc::new(config.clone()))?;
    let cancel = new_cancel_token();
    let Some(modlist) = services.get_modlist(false) else {
        eprintln!("error: modlist (index.json) could not be loaded");
        return Ok(());
    };
    let updates = services.get_updates(Some(modlist), None, &cancel, None)?;
    if updates.is_empty() {
        println!("No updates needed");
    } else {
        for u in &updates {
            println!("{u}");
        }
    }
    Ok(())
}

/// Relaunch the launcher in `upd` mode and exit (the `scripts` mod
/// is the launcher itself). Used by the headless CLI paths; the GUI
/// spawns the same way and then closes through its normal path.
pub fn restart_after_scripts_update(config: &Config) {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe)
            .arg("upd")
            .current_dir(&config.engines_dir)
            .spawn();
    }
    std::process::exit(0);
}

#[cfg(feature = "gui")]
fn run_gui(config: Arc<Config>, mode: GuiMode) -> i32 {
    let mode = match mode {
        GuiMode::Normal => q3v1d::gui::LaunchMode::Normal,
        GuiMode::Upd => q3v1d::gui::LaunchMode::Upd,
        GuiMode::FirstLaunch => q3v1d::gui::LaunchMode::FirstLaunch,
    };
    match q3v1d::gui::run(config, mode) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Q3V#1D: {e}");
            1
        }
    }
}

#[cfg(not(feature = "gui"))]
fn run_gui(_config: Arc<Config>, _mode: GuiMode) -> i32 {
    eprintln!("Q3V#1D: this binary was built without the `gui` feature");
    1
}
