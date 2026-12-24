use std::{env, fs, path::PathBuf, process::Command};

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

    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let rc_path = out_dir.join("koma_icon.rc");
    let obj_path = out_dir.join("koma_icon.o");

    // Strip any Windows verbatim prefix (`\\?\`) and escape backslashes for RC syntax.
    let icon_str = icon_path.to_string_lossy();
    let clean_icon = icon_str.strip_prefix(r"\\?\").unwrap_or(&icon_str);
    let escaped_icon = clean_icon.replace('\\', "\\\\");
    fs::write(&rc_path, format!("1 ICON \"{escaped_icon}\"\n"))?;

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
        return Err("failed to compile Windows icon resource with windres".into());
    }

    println!("cargo:rustc-link-arg-bin=koma-app={}", obj_path.display());
    Ok(())
}
