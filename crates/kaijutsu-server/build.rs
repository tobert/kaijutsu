fn main() {
    println!("cargo::rerun-if-changed=../../kaijutsu.capnp");
    println!("cargo::rerun-if-changed=../../kaishd.capnp");
    capnpc::CompilerCommand::new()
        .src_prefix("../../")
        .file("../../kaijutsu.capnp")
        .file("../../kaishd.capnp")
        .run()
        .expect("Failed to compile Cap'n Proto schemas");
}
