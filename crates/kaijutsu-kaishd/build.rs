fn main() {
    println!("cargo::rerun-if-changed=../../kaishd.capnp");
    capnpc::CompilerCommand::new()
        .src_prefix("../../")
        .file("../../kaishd.capnp")
        .run()
        .expect("Failed to compile kaishd.capnp");
}
