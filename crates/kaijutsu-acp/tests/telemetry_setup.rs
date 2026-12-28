//! A telemetry setting the OTLP exporter cannot be built from does not stop
//! the binary: it logs the cause to stderr and runs without export. Stdout
//! carries the protocol and stays clean.

use std::process::Command;

#[test]
fn an_unbuildable_otlp_exporter_is_an_error_message_not_a_panic() {
    // `--help` runs after the logging setup and contacts nothing.
    let output = Command::new(env!("CARGO_BIN_EXE_kaijutsu-acp"))
        .arg("--help")
        // An https endpoint needs TLS support, which is not built in. Nothing
        // listens on the port either.
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", "https://127.0.0.1:1")
        .env_remove("OTEL_SDK_DISABLED")
        .env_remove("KAIJUTSU_OTEL_FILE_DIR")
        .env_remove("RUST_LOG")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    assert!(stderr.contains("ERROR") && stderr.contains("OpenTelemetry export is off"), "{stderr}");
    assert!(!stdout.contains("OpenTelemetry"), "{stdout}");
}
