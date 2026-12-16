//! Game launch + Vulkan probe + small helpers.
//!
//! Port of the non-Qt parts of `base_methods.py`:
//! * `launch()` — reads `engine.txt` (line 1 = Vulkan engine,
//!   line 2 = OpenGL engine; a single line is treated as OpenGL,
//!   exactly like the Python), prefers Vulkan when the probe passes
//!   and `force_ogl` is false, expands `@` in args to the project
//!   root, `chmod +x` on Linux, spawns without a shell.
//! * `check_vulkan_support()` — honestly probes the Vulkan loader
//!   (create instance, enumerate physical devices, destroy), result
//!   cached for the process lifetime. Implemented with `ash`, which
//!   dlopens the loader at runtime — no Vulkan SDK needed to build.
//!   Without the `vulkan` feature it conservatively returns false
//!   (OpenGL fallback), never a wrong "yes".
//! * `check_url()` — HEAD first, tiny ranged GET as fallback.
//! * `caption()`, `get_relative_paths()`.

use crate::config::Config;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

pub const DEFAULT_LAUNCH_ARGS: &str =
    "+set fs_homepath \"@/baseq3/mods\" +set fs_basepath \"@/\" +set fs_game \"osp\" +set com_viewlog \"0\"";

pub fn caption() {
    println!("contacts of creator: https://telegram.me/konstalker");
    println!("you can add issue on github: https://github.com/konstalker/Q3V-1D/issues");
    println!("thank you for use Q3V#1D");
}

/// True if *url* answers (HEAD first, tiny ranged GET as fallback
/// for servers that reject HEAD with 405/501).
pub fn check_url(url: &str) -> bool {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    let agent = AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(Duration::from_secs(5))
            .build()
    });
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64)";
    // ureq surfaces 4xx/5xx as Err(Status(.., resp)); normalize both
    // shapes to a bare status code.
    let status_of = |r: Result<ureq::Response, ureq::Error>| -> Option<u16> {
        match r {
            Ok(resp) => Some(resp.status()),
            Err(ureq::Error::Status(_, resp)) => Some(resp.status()),
            Err(_) => None,
        }
    };
    if let Some(status) = status_of(agent.head(url).set("User-Agent", ua).call()) {
        if status == 200 {
            return true;
        }
        if status != 405 && status != 501 {
            return false;
        }
    }
    matches!(
        status_of(
            agent
                .get(url)
                .set("User-Agent", ua)
                .set("Range", "bytes=0-0")
                .call()
        ),
        Some(200) | Some(206)
    )
}

static VULKAN_CACHE: OnceLock<bool> = OnceLock::new();

/// Honestly probe Vulkan: loader present, instance creatable,
/// >= 1 physical device. Cached for the process lifetime.
pub fn check_vulkan_support() -> bool {
    *VULKAN_CACHE.get_or_init(probe_vulkan)
}

#[cfg(feature = "vulkan")]
fn probe_vulkan() -> bool {
    use ash::vk;
    use std::ffi::CStr;
    unsafe {
        let entry = match ash::Entry::load() {
            Ok(e) => e,
            Err(_) => return false,
        };
        let app_name = CStr::from_bytes_with_nul(b"VulkanCheck\0").unwrap();
        let engine_name = CStr::from_bytes_with_nul(b"NoEngine\0").unwrap();
        let app_info = vk::ApplicationInfo::default()
            .application_name(app_name)
            .application_version(vk::make_api_version(0, 1, 0, 0))
            .engine_name(engine_name)
            .engine_version(vk::make_api_version(0, 1, 0, 0))
            .api_version(vk::API_VERSION_1_0);
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance = match entry.create_instance(&create_info, None) {
            Ok(i) => i,
            Err(_) => return false,
        };
        let devices = instance.enumerate_physical_devices().unwrap_or_default();
        // ash::Instance destroys the VkInstance on drop.
        drop(instance);
        !devices.is_empty()
    }
}

#[cfg(not(feature = "vulkan"))]
fn probe_vulkan() -> bool {
    false
}

/// All files under *folder_path* as `/relative/posix` paths.
pub fn get_relative_paths(folder_path: &Path) -> Vec<String> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, base, out);
            } else if path.is_file() {
                if let Ok(rel) = path.strip_prefix(base) {
                    out.push(format!("/{}", rel.to_string_lossy().replace('\\', "/")));
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(folder_path, folder_path, &mut out);
    out
}

fn engine_exists(config: &Config, engine: &str) -> bool {
    if engine.is_empty() {
        return false;
    }
    let p = Path::new(engine);
    if p.is_absolute() {
        p.exists()
    } else {
        config.engines_dir.join(p).exists() || p.exists()
    }
}

fn resolve_engine(config: &Config, engine: &str) -> PathBuf {
    let p = Path::new(engine);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        config.engines_dir.join(p)
    }
}

fn split_args(s: &str) -> Vec<String> {
    // Python used shlex.split (posix). The `shlex` crate matches it;
    // on malformed quoting fall back to plain whitespace splitting
    // instead of failing the launch.
    shlex::split(s).unwrap_or_else(|| s.split_whitespace().map(|x| x.to_string()).collect())
}

/// Launch Quake 3 with the configured engine (Vulkan preferred).
///
/// `args`/`args2` may contain `@` = project root (parent of the
/// `engines/` directory). Returns true if the process was spawned,
/// false if no usable engine binary exists.
pub fn launch(config: &Config, args: &str, args2: &str, force_ogl: bool) -> bool {
    let parent = config.project_root();
    let parent_str = parent.to_string_lossy().replace('\\', "/");
    let args = args.replace('@', &parent_str);
    let args2 = args2.replace('@', &parent_str);

    let engine_file = config.engines_dir.join("engine.txt");
    let engine_file = if engine_file.is_file() {
        engine_file
    } else {
        PathBuf::from("engine.txt")
    };
    let Ok(text) = std::fs::read_to_string(&engine_file) else {
        return false;
    };
    let lines: Vec<&str> = text.trim_end().split('\n').collect();
    let (vk_engine, ogl_engine) = if lines.len() >= 2 {
        (lines[0], lines[1])
    } else if lines.len() == 1 {
        ("", lines[0])
    } else {
        ("", "")
    };

    let vk_ok = engine_exists(config, vk_engine);
    let ogl_ok = engine_exists(config, ogl_engine);
    if !vk_ok && !ogl_ok {
        return false;
    }

    let engine = if !force_ogl && vk_ok && check_vulkan_support() {
        vk_engine
    } else if ogl_ok {
        ogl_engine
    } else {
        vk_engine
    };

    let engine_path = resolve_engine(config, engine);

    #[cfg(unix)]
    if config.s_data == "linux" {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&engine_path) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(&engine_path, perms);
        }
    }

    let mut cmd = std::process::Command::new(&engine_path);
    cmd.args(split_args(&args)).args(split_args(&args2));
    cmd.current_dir(&config.engines_dir);
    cmd.spawn().is_ok()
}
