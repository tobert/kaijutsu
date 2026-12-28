fn main() {
    // The schema lives outside this package, so cargo's default rerun rule
    // never sees it. Without this line the generated code keeps the old method
    // ordinals after a schema edit.
    println!("cargo::rerun-if-changed=../../kaijutsu.capnp");
    println!("cargo::rerun-if-changed=../../kaishd.capnp");
    println!("cargo::rerun-if-changed=../../xr.capnp");
    capnpc::CompilerCommand::new()
        .src_prefix("../../")
        .file("../../kaijutsu.capnp")
        .file("../../kaishd.capnp")
        .file("../../xr.capnp")
        .run()
        .expect("Failed to compile Cap'n Proto schemas");
}
