//! Compile GLSL shaders to SPIR-V via `glslc` when the `openxr` feature is enabled.

use std::{env, path::PathBuf, process::Command};

fn main() {
    if env::var_os("CARGO_FEATURE_OPENXR").is_none() {
        return;
    }
    println!("cargo:rerun-if-changed=shaders");
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    for name in ["fullscreen.vert", "room.frag"] {
        let src = PathBuf::from("shaders").join(name);
        let dst = out.join(format!("{name}.spv"));
        let status = Command::new("glslc")
            .args(["-O", "-I", "shaders", "-o"])
            .arg(&dst)
            .arg(&src)
            .output()
            .expect("running glslc (install shaderc)");
        if !status.status.success() {
            panic!(
                "glslc failed on {name}:\n{}",
                String::from_utf8_lossy(&status.stderr)
            );
        }
    }
}
