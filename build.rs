use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RC");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let icon = manifest_dir.join("assets").join("video_dupes.ico");
    println!("cargo:rerun-if-changed={}", icon.display());

    // The icon is compiled into the executable's Win32 resources, so Explorer,
    // the taskbar and shortcuts all receive it from the executable itself.
    let rc = out_dir.join("video_dupes.rc");
    let res = out_dir.join("video_dupes.res");
    let icon_path = icon.to_string_lossy().replace('\\', "/");
    assert!(
        icon.is_file(),
        "application icon not found: {}",
        icon.display()
    );
    // Resource ID 1 (IDI_ICON1) is the lowest-numbered icon group, so Explorer,
    // the taskbar and shortcuts pick it as the main executable icon.
    fs::write(
        &rc,
        format!("#define IDI_ICON1 1\nIDI_ICON1 ICON \"{icon_path}\"\n"),
    )
    .expect("failed to write icon resource");

    let rc_compiler = resource_compiler();
    let output = Command::new(&rc_compiler)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res)
        .arg(&rc)
        .output()
        .unwrap_or_else(|error| panic!("failed to run {}: {error}", rc_compiler.display()));
    if !output.status.success() {
        panic!(
            "{} failed: {}",
            rc_compiler.display(),
            String::from_utf8_lossy(&output.stdout)
        );
    }

    println!("cargo:rustc-link-arg-bin=video_dupes={}", res.display());
}

fn resource_compiler() -> PathBuf {
    if let Some(path) = env::var_os("RC") {
        return path.into();
    }

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => "x64",
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        other => panic!("unsupported Windows architecture for icon resource: {other:?}"),
    };
    let program_files =
        env::var_os("ProgramFiles(x86)").unwrap_or_else(|| r"C:\Program Files (x86)".into());
    let kits = PathBuf::from(program_files)
        .join("Windows Kits")
        .join("10")
        .join("bin");
    let mut candidates: Vec<PathBuf> = fs::read_dir(&kits)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().join(arch).join("rc.exe"))
        .filter(|path| path.is_file())
        .collect();
    candidates.sort();
    candidates.pop().unwrap_or_else(|| {
        panic!(
            "rc.exe not found under {}; install the Windows SDK or set RC",
            kits.display()
        )
    })
}
