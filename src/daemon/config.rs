//! The daemon's user configuration.

use std::{
    io,
    path::{Path, PathBuf},
};

use serde::Deserialize;

pub const CONFIG_ENV: &str = "MAKI_PEER_CONFIG";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub transport: Transport,
    pub trust: Trust,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Transport {
    pub ssh: String,
    pub seeds: Vec<String>,
}

impl Default for Transport {
    fn default() -> Self {
        Self {
            ssh: "ssh".to_owned(),
            seeds: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Trust {
    pub strict: bool,
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        if let Some(path) = std::env::var_os(CONFIG_ENV) {
            return Some(PathBuf::from(path));
        }
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
        Some(base.join("maki-peer").join("config.toml"))
    }

    pub fn load() -> io::Result<Self> {
        match Self::path() {
            Some(path) => Self::from_path(&path),
            None => Ok(Self::default()),
        }
    }

    pub fn from_path(path: &Path) -> io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_a_local_daemon_with_no_seeds() {
        let config = Config::default();
        assert_eq!(config.transport.ssh, "ssh");
        assert!(config.transport.seeds.is_empty());
        assert!(!config.trust.strict);
    }

    #[test]
    fn a_file_overrides_what_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[transport]
ssh = "/usr/bin/ssh"
seeds = ["me@box2", "me@box3"]

[trust]
strict = true
"#,
        )
        .unwrap();

        let config = Config::from_path(&path).unwrap();
        assert_eq!(config.transport.ssh, "/usr/bin/ssh");
        assert_eq!(config.transport.seeds, ["me@box2", "me@box3"]);
        assert!(config.trust.strict);
    }

    #[test]
    fn a_missing_file_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            Config::from_path(&dir.path().join("absent.toml")).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn invalid_toml_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "not [ valid").unwrap();
        let err = Config::from_path(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
