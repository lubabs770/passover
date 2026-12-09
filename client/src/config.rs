//! ~/.config/passover/config.toml. Precedence: CLI flags > PASSOVER_TOKEN > config file > defaults.
//! The token itself lives in ~/.config/passover/token (mode 600), never in config.toml.

use std::{fs, io, os::unix::fs::OpenOptionsExt, path::PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    pub host: String,
    #[serde(skip)]
    pub token: String,
    pub only: Vec<String>,
    pub except: Vec<String>,
    /// Stream resolution multiplier; 0 = auto (the Sway output's scale).
    pub scale: f64,
    /// Mac points shown per screen point here; 2 / output scale is pixel-perfect from a Retina Mac.
    pub zoom: f64,
    pub control_port: u16,
    pub video_port: u16,
}

impl Default for Config {
    fn default() -> Self {
        Self { host: String::new(), token: String::new(), only: vec![], except: vec![], scale: 0.0, zoom: 1.0, control_port: 7420, video_port: 7421 }
    }
}

pub fn dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("passover")
}

/// Largest scale among the active Sway outputs, if swaymsg can tell us.
pub fn sway_output_scale() -> Option<f64> {
    let out = std::process::Command::new("swaymsg").args(["-t", "get_outputs", "-r"]).output().ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v.as_array()?.iter().filter(|o| o["active"] == true).filter_map(|o| o["scale"].as_f64()).reduce(f64::max)
}

pub fn load() -> Result<Config, String> {
    let path = dir().join("config.toml");
    let mut cfg = match fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?,
        Err(_) => Config::default(),
    };
    cfg.token = fs::read_to_string(dir().join("token")).ok().and_then(|t| Some(t.lines().next()?.trim().to_string())).unwrap_or_default();
    Ok(cfg)
}

pub fn save(cfg: &Config) -> io::Result<()> {
    fs::create_dir_all(dir())?;
    let text = toml::to_string(cfg).map_err(io::Error::other)?;
    fs::write(dir().join("config.toml"), format!("# written by `passover setup`; CLI flags override these\n{text}"))?;
    if !cfg.token.is_empty() {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(dir().join("token"))?;
        io::Write::write_all(&mut f, format!("{}\n", cfg.token).as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_without_token() {
        let cfg = Config { host: "mac.local".into(), token: "secret".into(), only: vec!["@dev".into()], scale: 1.5, ..Config::default() };
        let text = toml::to_string(&cfg).unwrap();
        assert!(!text.contains("secret")); // the token only ever goes to the 600 token file
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back, Config { token: String::new(), ..cfg });
        let partial: Config = toml::from_str("host = \"x\"").unwrap(); // missing keys fall back to defaults
        assert_eq!(partial.control_port, 7420);
    }
}
