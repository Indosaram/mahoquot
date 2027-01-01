use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::Command;

const GATEWAY_SIDECAR: &str = "mahoquot-gateway";

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest_dir.clone());

    let proxy_dir = resolve_proxy_dir(&repo_root);
    if let Some(ref dir) = proxy_dir {
        println!("cargo:warning=using proxy directory: {}", dir.display());
    } else {
        println!(
            "cargo:warning=mahoquot-gateway sources not found at the repository root; sidecar will not be auto-staged"
        );
    }

    if skip_gateway_build() {
        assert_sidecar_staged();
    } else {
        stage_bundle_sidecar(proxy_dir.as_deref());
        sync_dev_gateway();
    }
    disable_tauri_sidecar_copy();

    let target = std::env::var("TARGET").unwrap_or_default();
    let mut attributes = tauri_build::Attributes::new();
    if target.contains("windows") {
        let Some(icon) = generated_windows_icon() else {
            panic!("failed to generate Windows icon from icons/icon.png");
        };
        attributes = attributes
            .windows_attributes(tauri_build::WindowsAttributes::new().window_icon_path(icon));
    }
    tauri_build::try_build(attributes).expect("failed to run Tauri build script");
}

fn generated_windows_icon() -> Option<PathBuf> {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").ok()?);
    let output = PathBuf::from(std::env::var("OUT_DIR").ok()?).join("mahoquot.ico");
    let decoder = png::Decoder::new(BufReader::new(
        std::fs::File::open(manifest_dir.join("icons/icon.png")).ok()?,
    ));
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buffer).ok()?;
    let pixels = &buffer[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => pixels
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        _ => return None,
    };
    let image = ico::IconImage::from_rgba_data(info.width, info.height, rgba);
    let entry = ico::IconDirEntry::encode(&image).ok()?;
    let mut directory = ico::IconDir::new(ico::ResourceType::Icon);
    directory.add_entry(entry);
    directory
        .write(BufWriter::new(std::fs::File::create(&output).ok()?))
        .ok()?;
    Some(output)
}

/// tauri-build re-copies every `externalBin` beside the executable on each run.
/// `sync_dev_gateway` owns that copy, so hide the entry from this process only;
/// the Tauri CLI still bundles the sidecar from the unmodified configuration.
fn disable_tauri_sidecar_copy() {
    let mut config: serde_json::Value = std::env::var("TAURI_CONFIG")
        .map(|value| serde_json::from_str(&value).expect("TAURI_CONFIG must be JSON"))
        .unwrap_or_else(|_| serde_json::json!({}));
    config["bundle"]["externalBin"] = serde_json::Value::Null;
    std::env::set_var("TAURI_CONFIG", config.to_string());
}

fn resolve_proxy_dir(repo_root: &Path) -> Option<PathBuf> {
    println!("cargo:rerun-if-env-changed=MAHOQUOT_PROXY_DIR");
    if let Ok(value) = std::env::var("MAHOQUOT_PROXY_DIR") {
        let path = repo_root.join(&value);
        assert!(
            !value.is_empty() && path.join("Cargo.toml").is_file(),
            "Invalid proxy directory: {}",
            path.display()
        );
        return Some(path.canonicalize().expect("cannot resolve proxy directory"));
    }
    repo_root.join("Cargo.toml").is_file().then(|| {
        repo_root
            .canonicalize()
            .expect("cannot resolve proxy directory")
    })
}

/// Only an affirmative value skips, so `MAHOQUOT_SKIP_GATEWAY_BUILD=0` still builds.
fn skip_gateway_build() -> bool {
    println!("cargo:rerun-if-env-changed=MAHOQUOT_SKIP_GATEWAY_BUILD");
    std::env::var("MAHOQUOT_SKIP_GATEWAY_BUILD").is_ok_and(|value| {
        ["1", "true", "yes"]
            .iter()
            .any(|truthy| value.trim().eq_ignore_ascii_case(truthy))
    })
}

fn executable_suffix() -> &'static str {
    let target = std::env::var("TARGET").expect("build target");
    if target.contains("windows") {
        ".exe"
    } else {
        ""
    }
}

fn staged_sidecar() -> PathBuf {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("crate directory"));
    let target = std::env::var("TARGET").expect("build target");
    manifest
        .join("gateways")
        .join(format!("{GATEWAY_SIDECAR}-{target}{}", executable_suffix()))
}

fn profile_dir() -> PathBuf {
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("Cargo output directory"));
    out.ancestors()
        .nth(3)
        .expect("Cargo profile directory")
        .to_path_buf()
}

fn assert_sidecar_staged() {
    let staged = staged_sidecar();
    assert!(staged.is_file(), "missing sidecar: {}", staged.display());
    println!("cargo:rerun-if-changed={}", staged.display());
}

/// Watches what the gateway binary is compiled from. The desktop and mobile
/// crates are excluded by name so a newly added gateway crate is never missed.
fn watch_gateway_inputs(proxy: &Path) {
    for input in ["Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={}", proxy.join(input).display());
    }
    // Embedded by the gateway's static_pages.rs.
    let management_page = proxy.join("ui/index.html");
    if management_page.is_file() {
        println!("cargo:rerun-if-changed={}", management_page.display());
    }
    let crates = proxy.join("crates");
    let Ok(entries) = std::fs::read_dir(&crates) else {
        // A proxy with another layout: a missing path makes Cargo always rerun.
        println!("cargo:rerun-if-changed={}", crates.display());
        return;
    };
    for entry in entries {
        let entry = entry.expect("read gateway crates");
        if !["monitor-ui", "monitor-mobile"]
            .iter()
            .any(|ui| entry.file_name() == *ui)
        {
            println!("cargo:rerun-if-changed={}", entry.path().display());
        }
    }
}

fn stage_bundle_sidecar(proxy_dir: Option<&Path>) {
    let started = std::time::SystemTime::now();
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("crate directory"));
    let target = std::env::var("TARGET").expect("build target");
    println!("cargo:rerun-if-env-changed=CARGO_TARGET_DIR");
    let script = manifest
        .ancestors()
        .nth(2)
        .expect("repository root")
        .join("scripts/setup-gateway.sh");
    println!("cargo:rerun-if-changed={}", script.display());
    let proxy = proxy_dir.expect("proxy source is required to build sidecars");
    watch_gateway_inputs(proxy);
    use std::hash::{Hash, Hasher};
    let mut identity = std::collections::hash_map::DefaultHasher::new();
    proxy.hash(&mut identity);
    let sidecar_target = profile_dir()
        .join("sidecar-build")
        .join(format!("{:016x}", identity.finish()));
    let status = Command::new("bash")
        .arg(script)
        .env("MAHOQUOT_PROXY_DIR", proxy)
        .env("MAHOQUOT_BUILD_TARGET", &target)
        .env("CARGO_TARGET_DIR", sidecar_target)
        .env(
            "MAHOQUOT_BUILD_PROFILE",
            std::env::var("PROFILE").expect("build profile"),
        )
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("CARGO_PKG_NAME")
        .env_remove("OUT_DIR")
        .status()
        .expect("run sidecar setup");
    assert!(status.success(), "sidecar setup failed");
    assert_sidecar_staged();

    // Cargo reruns this script when a watched file is newer than the script's
    // start, which a sidecar staged just now always is. Backdate it (by an hour, as
    // starting this process can itself take a minute on a busy disk) so the next
    // desktop-only edit does not run everything again.
    let staged = staged_sidecar();
    let modified = staged.metadata().and_then(|meta| meta.modified());
    if modified.expect("read staged sidecar time") >= started {
        set_modified(&staged, started - std::time::Duration::from_secs(3600));
    }
}

fn set_modified(path: &Path, time: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(time))
        .expect("set sidecar modification time");
}

fn sync_dev_gateway() {
    let source = staged_sidecar();
    let destination = profile_dir().join(format!("{GATEWAY_SIDECAR}{}", executable_suffix()));
    let staged = source.metadata().expect("read staged sidecar");
    let modified = staged.modified().expect("read staged sidecar time");
    if destination.metadata().is_ok_and(|current| {
        current.len() == staged.len() && current.modified().is_ok_and(|time| time == modified)
    }) {
        return;
    }
    // Replace rather than overwrite: a fresh destination lets fs::copy clone the
    // file on APFS/Btrfs/XFS, and a running gateway keeps its own inode.
    match std::fs::remove_file(&destination) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            panic!("replace {}: {error}", destination.display())
        }
        _ => {}
    }
    std::fs::copy(&source, &destination).expect("copy sidecar beside desktop executable");
    set_modified(&destination, modified);
}
