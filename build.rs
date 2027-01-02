use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RC");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let executable = out_dir
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "build"))
        .and_then(|path| path.parent())
        .expect("build output directory has no target profile directory")
        .join(format!(
            "VOID_CLEANER{}",
            if target_os == "windows" { ".exe" } else { "" }
        ));
    println!(
        "cargo:rustc-env=CARGO_BIN_EXE_video_dupes={}",
        executable.display()
    );

    if target_os != "windows" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest_dir.join("assets").join("video_dupes.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    // Версия ресурса всегда синхронна с [package].version в Cargo.toml.
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    let version = env!("CARGO_PKG_VERSION");
    let [major, minor, patch, build] = windows_version_parts(version);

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
    // The .ico must carry every standard Explorer/link size; a missing size
    // makes shortcuts fall back to a blank/default icon on some DPI scales.
    assert_icon_sizes(&icon, &[16, 32, 48, 256]);
    // Resource ID 1 (IDI_ICON1) is the lowest-numbered icon group, so Explorer,
    // the taskbar and shortcuts pick it as the main executable icon.
    fs::write(
        &rc,
        format!(
            "#define IDI_ICON1 1\n\
             IDI_ICON1 ICON \"{icon_path}\"\n\
             \n\
             1 VERSIONINFO\n\
             FILEVERSION {major},{minor},{patch},{build}\n\
             PRODUCTVERSION {major},{minor},{patch},{build}\n\
             FILEOS 0x40004\n\
             FILETYPE 0x1\n\
             BEGIN\n\
               BLOCK \"StringFileInfo\"\n\
               BEGIN\n\
                 BLOCK \"040904E4\"\n\
                 BEGIN\n\
                   VALUE \"FileDescription\", \"VOID_CLEANER\"\n\
                   VALUE \"FileVersion\", \"{version}\"\n\
                   VALUE \"ProductName\", \"VOID_CLEANER\"\n\
                   VALUE \"ProductVersion\", \"{version}\"\n\
                   VALUE \"InternalName\", \"VOID_CLEANER\"\n\
                   VALUE \"OriginalFilename\", \"VOID_CLEANER.exe\"\n\
                 END\n\
               END\n\
               BLOCK \"VarFileInfo\"\n\
               BEGIN\n\
                 VALUE \"Translation\", 0x409, 1252\n\
               END\n\
             END\n"
        ),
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

    println!("cargo:rustc-link-arg-bin=VOID_CLEANER={}", res.display());
}

/// Ресурсные `FILEVERSION`/`PRODUCTVERSION` в Win32 принимают ровно четыре
/// числовых компонента, даже если semver содержит два или три.
fn windows_version_parts(version: &str) -> [u16; 4] {
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let mut parts = core.split('.').map(|part| part.parse::<u16>().unwrap_or(0));
    [
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    ]
}

/// Проверяет, что `.ico` содержит все обязательные размеры (16, 32, 48, 256 px):
/// именно их Windows Explorer и `.lnk` запрашивают при отрисовке значка.
fn assert_icon_sizes(icon: &std::path::Path, required: &[u16]) {
    let bytes = fs::read(icon).unwrap_or_else(|error| {
        panic!("failed to read icon {}: {error}", icon.display());
    });
    assert!(
        bytes.len() >= 6 && u16::from_le_bytes([bytes[0], bytes[1]]) == 0 && bytes[2] == 1,
        "{} is not a valid .ico file",
        icon.display()
    );
    let count = usize::from(u16::from_le_bytes([bytes[4], bytes[5]]));
    assert!(
        bytes.len() >= 6 + count * 16,
        "{} has a truncated .ico directory",
        icon.display()
    );
    let mut sizes = Vec::with_capacity(count);
    for index in 0..count {
        let entry = 6 + index * 16;
        let width = if bytes[entry] == 0 {
            256
        } else {
            u16::from(bytes[entry])
        };
        sizes.push(width);
    }
    for size in required {
        assert!(
            sizes.contains(size),
            "{} is missing the required {size}px icon size (found: {sizes:?})",
            icon.display()
        );
    }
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
