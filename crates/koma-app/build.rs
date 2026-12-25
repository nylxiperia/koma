use std::{env, fs, path::PathBuf, process::Command};

fn parse_version(raw: &str) -> (u16, u16, u16, u16) {
    let mut parts = raw
        .split(['.', '-', '+'])
        .take(4)
        .map(|s| s.parse::<u16>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let icon_path = manifest_dir
        .join("..")
        .join("..")
        .join("assets")
        .join("koma.ico")
        .canonicalize()?;
    println!("cargo:rerun-if-changed={}", icon_path.display());
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
    let (major, minor, patch, build) = parse_version(&version);

    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let rc_path = out_dir.join("koma.rc");
    let obj_path = out_dir.join("koma_res.o");

    // Strip any Windows verbatim prefix (`\\?\`) and escape backslashes for RC syntax.
    let icon_str = icon_path.to_string_lossy();
    let clean_icon = icon_str.strip_prefix(r"\\?\").unwrap_or(&icon_str);
    let escaped_icon = clean_icon.replace('\\', "\\\\");
    let rc = format!(
        r#"1 ICON "{escaped_icon}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},{build}
PRODUCTVERSION {major},{minor},{patch},{build}
FILEOS 0x40004L
FILETYPE 0x1L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "FileDescription", "Koma Manga Reader"
            VALUE "FileVersion", "{version}"
            VALUE "InternalName", "koma"
            VALUE "OriginalFilename", "koma.exe"
            VALUE "ProductName", "Koma"
            VALUE "ProductVersion", "{version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );
    fs::write(&rc_path, rc)?;

    let mut compiled = false;
    for tool in ["llvm-windres", "windres", "x86_64-w64-mingw32-windres"] {
        let status = Command::new(tool)
            .args(["-O", "coff"])
            .arg(&rc_path)
            .arg(&obj_path)
            .status();
        if let Ok(status) = status
            && status.success()
        {
            compiled = true;
            break;
        }
    }

    if !compiled {
        return Err("failed to compile Windows resource with windres".into());
    }

    println!("cargo:rustc-link-arg-bin=koma={}", obj_path.display());
    Ok(())
}
