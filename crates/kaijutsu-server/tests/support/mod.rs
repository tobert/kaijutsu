/// Make `name` a live root character in `data_dir`'s `kernel.db`, the way
/// `kaijutsu-server init` does, so `create_shared_kernel` will start.
pub fn init_root(data_dir: &std::path::Path, name: &str) -> kaijutsu_types::PrincipalId {
    let principal_id = kaijutsu_types::PrincipalId::new();
    let db = kaijutsu_kernel::KernelDb::open(data_dir.join("kernel.db")).unwrap();
    db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
        principal_id,
        name: name.to_string(),
        created_at: 1,
        retired_at: None,
        handoff_ctx: None,
        root_ctx: None,
        root: true,
    }).unwrap();
    principal_id
}

/// Seed host-only `rc/<name>/authority.toml` from the shipped `person` template.
#[allow(dead_code)] // Shared helper: not every test binary that compiles `support` uses it.
pub fn seed_root_authority(mounts: &kaijutsu_server::config_mounts::ConfigMounts, name: &str) {
    let rc_root = mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
    let person = kaijutsu_kernel::authority_seed::authority_template("person")
        .expect("shipped person authority template");
    kaijutsu_kernel::authority_seed::write_authority_file_if_absent(&rc_root, name, person)
        .expect("seed root authority.toml");
}
