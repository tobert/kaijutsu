//! `--monty-experiment`: off by default, refused loudly by a build without
//! the `monty` feature, and registering the broker instance when honored.
use kaijutsu_kernel::{Kernel, mcp::InstanceId};
use kaijutsu_server::{SshServerConfig, ssh::enable_experiments};

async fn has_monty(kernel: &Kernel) -> bool {
    kernel.broker().list_instances().await.contains(&InstanceId::new("builtin.monty"))
}

#[tokio::test]
async fn the_flag_is_off_by_default_and_registers_nothing() {
    let kernel = Kernel::new_ephemeral("monty-flag-off").await;
    let config = SshServerConfig::production(0);
    assert!(!config.monty_experiment);
    enable_experiments(&kernel, &config).await.unwrap();
    assert!(!has_monty(&kernel).await);
}

#[cfg(not(feature = "monty"))]
#[tokio::test]
async fn a_build_without_the_monty_feature_refuses_the_flag() {
    let kernel = Kernel::new_ephemeral("monty-flag-refused").await;
    let mut config = SshServerConfig::production(0);
    config.monty_experiment = true;
    let err = enable_experiments(&kernel, &config).await.unwrap_err();
    assert!(err.contains("--features monty"), "{err}");
    assert!(!has_monty(&kernel).await);
}

#[cfg(feature = "monty")]
#[tokio::test]
async fn a_monty_build_with_the_flag_registers_the_instance() {
    let kernel = Kernel::new_ephemeral("monty-flag-on").await;
    let mut config = SshServerConfig::production(0);
    config.monty_experiment = true;
    enable_experiments(&kernel, &config).await.unwrap();
    assert!(has_monty(&kernel).await);
}
