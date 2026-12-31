fn main() {
    // The schemas live outside this package, so cargo's default rerun rule
    // never sees them. Without these lines the generated code keeps old
    // ordinals after a schema edit.
    let schemas = [
        "common.capnp",
        "ui.capnp",
        "console.capnp",
        "control.capnp",
        "audio.capnp",
        "video.capnp",
        "xr.capnp",
        "surface.capnp",
        "kaishd.capnp",
    ];
    let mut command = capnpc::CompilerCommand::new();
    command
        .src_prefix("../../schema")
        .import_path("../../schema");
    for schema in schemas {
        println!("cargo::rerun-if-changed=../../schema/{schema}");
        command.file(format!("../../schema/{schema}"));
    }
    command.run().expect("Failed to compile Cap'n Proto schemas");
}
