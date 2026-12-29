fn main() {
    println!("cargo::rerun-if-changed=../../schema/kaishd.capnp");
    capnpc::CompilerCommand::new()
        .src_prefix("../../schema")
        .file("../../schema/kaishd.capnp")
        .run()
        .expect("Failed to compile kaishd.capnp");
}
