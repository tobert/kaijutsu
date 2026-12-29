fn main() {
    // The schemas live outside this package, so cargo's default rerun rule
    // never sees them. Without these lines the generated code keeps old
    // ordinals after a schema edit.
    for schema in [
        "common.capnp",
        "ui.capnp",
        "console.capnp",
        "control.capnp",
        "audio.capnp",
        "video.capnp",
        "xr.capnp",
        "kaishd.capnp",
    ] {
        println!("cargo::rerun-if-changed=../../{schema}");
    }
    capnpc::CompilerCommand::new()
        .src_prefix("../../")
        .import_path("../../")
        .file("../../common.capnp")
        .file("../../ui.capnp")
        .file("../../console.capnp")
        .file("../../control.capnp")
        .file("../../audio.capnp")
        .file("../../video.capnp")
        .file("../../xr.capnp")
        .file("../../kaishd.capnp")
        .run()
        .expect("Failed to compile Cap'n Proto schemas");
}
