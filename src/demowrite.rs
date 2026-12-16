//! Demo conversion config generator.
//!
//! Port of `demowrite.py`: walk `baseq3/mods/osp/demos/*.dm_68`,
//! write `batchconvert.cfg` chaining `demo` -> `video-pipe` steps,
//! then launch the game with `+exec video.cfg +exec batchconvert.cfg`.

use crate::config::Config;
use crate::error::Result;
use crate::launch_game::{launch, DEFAULT_LAUNCH_ARGS};

pub fn demowrite(config: &Config) -> Result<()> {
    let load_wait = "300";
    let demo_dir = config.project_root().join("baseq3/mods/osp/demos");
    let out_cfg = config
        .project_root()
        .join("baseq3/mods/osp/batchconvert.cfg");

    let mut demos: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&demo_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".dm_68") {
                demos.push(name);
            }
        }
    }
    demos.sort();

    let mut lines: Vec<String> = Vec::new();
    for (i, demo) in demos.iter().enumerate() {
        let name = demo.strip_suffix(".dm_68").unwrap_or(demo);
        let step = format!("step{i}");
        let next_step = if i + 1 < demos.len() {
            format!("step{}", i + 1)
        } else {
            "final".to_string()
        };
        lines.push(format!(
            "set {step} \"stopvideo; demo {name}; wait {load_wait}; video-pipe; set nextdemo vstr {next_step}\""
        ));
    }
    lines.push("set final \"stopvideo; quit\"".to_string());
    lines.push("vstr step0".to_string());

    std::fs::write(&out_cfg, lines.join("\n"))?;
    println!(
        "[info] Demo conversion complete: {} demos written to {}",
        demos.len(),
        out_cfg.display()
    );
    println!("[info] Starting Q3 quake...");
    launch(
        config,
        DEFAULT_LAUNCH_ARGS,
        "+exec video.cfg +exec batchconvert.cfg",
        false,
    );
    Ok(())
}
