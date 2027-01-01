use std::{path::Path, time::Duration};
use tokio::{process::Command, time::timeout};

async fn startup_error(base: &Path, config_override: Option<&str>) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_insanity"));
    cmd.current_dir(base)
        .env("RUST_LOG", "error")
        .env("XDG_CONFIG_HOME", base.join(".config"))
        .args(["--dir", "data"])
        .kill_on_drop(true);
    if let Some(config) = config_override {
        std::fs::write(base.join("config.toml"), config).unwrap();
        cmd.args(["--config-file", "config.toml"]);
    }
    let output = timeout(Duration::from_secs(5), cmd.output())
        .await
        .expect("invalid configuration should stop startup")
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let log = std::fs::read_to_string(base.join("data/insanity.log")).unwrap();
    let cause = stdout.trim_end().strip_prefix("Error: ").unwrap();
    assert_eq!(log.matches("Insanity shutdown").count(), 1);
    assert!(
        log.contains(&format!("Insanity shutdown with error: {cause}")),
        "{log}"
    );
    stdout
}

#[tokio::test]
async fn missing_servers_fail_before_terminal_startup_with_or_without_a_room() {
    for config in ["", "room = 'test'\nbridge = []"] {
        let dir = tempfile::tempdir().unwrap();
        let error = startup_error(dir.path(), Some(config)).await;
        assert!(
            error.starts_with("Error: No Baybridge servers configured"),
            "{error}"
        );
        assert!(error.contains("--bridge"));
    }
}

#[tokio::test]
async fn invalid_config_prints_context_and_cause_to_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let error = startup_error(dir.path(), Some("bridge = [")).await;
    assert!(error.starts_with("Error: Invalid config file"), "{error}");
    assert!(error.contains("TOML parse error"), "{error}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn missing_servers_show_the_default_path_and_any_relative_override() {
    for config in [None, Some("")] {
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join(".config/insanity/config.toml");
        std::fs::create_dir_all(default.parent().unwrap()).unwrap();
        std::fs::write(&default, "").unwrap();
        let error = startup_error(dir.path(), config).await;
        let custom = dir.path().join("config.toml");
        let active = if config.is_some() { &custom } else { &default };
        assert!(
            error.contains(&format!("Set bridge in {}", active.display())),
            "{error}"
        );
        assert!(error.contains(default.to_str().unwrap()), "{error}");
        assert_eq!(error.contains("overrides"), config.is_some());
    }
}
