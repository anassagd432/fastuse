fn main() {
    println!("cargo:rerun-if-changed=assets/windows/fastuse.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    use std::{path::PathBuf, process::Command};
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let rc = out.join("wing.rc");
    let icon = std::env::current_dir()
        .unwrap()
        .join("assets/windows/fastuse.ico");
    std::fs::write(
        &rc,
        format!(
            "1 ICON \"{}\"\n",
            icon.display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    let obj = out.join(if msvc { "wing.res" } else { "wing.o" });
    let status = if msvc {
        let sdk = PathBuf::from(std::env::var_os("ProgramFiles(x86)").unwrap_or_default())
            .join("Windows Kits/10/bin");
        let exe = std::fs::read_dir(sdk)
            .into_iter()
            .flatten()
            .flatten()
            .map(|d| d.path().join("x64/rc.exe"))
            .filter(|f| f.is_file())
            .max()
            .unwrap_or_else(|| "rc.exe".into());
        Command::new(exe)
            .args(["/nologo", "/fo"])
            .arg(&obj)
            .arg(rc)
            .status()
    } else {
        Command::new("windres").arg(rc).arg(&obj).status()
    };
    if status.is_ok_and(|s| s.success()) {
        println!("cargo:rustc-link-arg={}", obj.display());
    } else {
        println!("cargo:warning=Windows resource compiler unavailable; skipping executable icon");
    }
}
