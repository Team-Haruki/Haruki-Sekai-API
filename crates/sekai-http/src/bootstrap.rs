//! Startup steps every binary shares besides logging
//! ([`crate::logging::init`]), metrics ([`crate::telemetry::install`]) and the
//! shutdown signal ([`crate::server::shutdown_signal`]): finding and parsing
//! the YAML config file. The global allocator stays in each binary.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

/// Environment variable naming the config file.
pub const CONFIG_PATH_ENV: &str = "CONFIG_PATH";
/// The config file used when `CONFIG_PATH` is not set (working directory).
pub const DEFAULT_CONFIG_PATH: &str = "haruki-sekai-configs.yaml";

/// The config file path: `CONFIG_PATH`, else [`DEFAULT_CONFIG_PATH`].
pub fn config_path() -> String {
    std::env::var(CONFIG_PATH_ENV).unwrap_or_else(|_| DEFAULT_CONFIG_PATH.to_string())
}

/// Parse the YAML file at [`config_path`] into `T`.
pub fn load_config<T: serde::de::DeserializeOwned>() -> anyhow::Result<T> {
    load_config_from(&config_path())
}

/// Parse the YAML file at `config_path` into `T`.
pub fn load_config_from<T: serde::de::DeserializeOwned>(config_path: &str) -> anyhow::Result<T> {
    let path = Path::new(config_path);
    let file = File::open(path)
        .map_err(|e| anyhow::anyhow!("Failed to open config file '{}': {}", config_path, e))?;
    let reader = BufReader::new(file);
    let config: T = serde_yaml::from_reader(reader)
        .map_err(|e| anyhow::anyhow!("Failed to parse config: {}", e))?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize, Debug, PartialEq)]
    struct Sample {
        name: String,
    }

    #[test]
    fn loads_yaml_and_reports_open_and_parse_errors() {
        let dir = std::env::temp_dir().join(format!("sekai_http_config_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.yaml");
        std::fs::write(&good, "name: haruki\n").unwrap();
        let loaded: Sample = load_config_from(good.to_str().unwrap()).unwrap();
        assert_eq!(loaded.name, "haruki");

        let missing = dir.join("missing.yaml");
        let error = load_config_from::<Sample>(missing.to_str().unwrap()).unwrap_err();
        assert!(error.to_string().starts_with(&format!(
            "Failed to open config file '{}': ",
            missing.display()
        )));

        let bad = dir.join("bad.yaml");
        std::fs::write(&bad, "name: [unclosed\n").unwrap();
        let error = load_config_from::<Sample>(bad.to_str().unwrap()).unwrap_err();
        assert!(error.to_string().starts_with("Failed to parse config: "));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
