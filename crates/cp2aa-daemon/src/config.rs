//! Persisted configuration in `/data/config.json`, written atomically (tmp + fsync + rename) so a
//! power cut mid-write never corrupts it (GUARDRAIL 4).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub fps: u32,
    pub aa_dpi: u32,
    pub margin_px: u32,
    pub screen_w: u32,
    pub screen_h: u32,
    pub wifi_passphrase: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            fps: 30,
            aa_dpi: 140,
            margin_px: 80,
            screen_w: 800,
            screen_h: 480,
            wifi_passphrase: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("io {0}")]
    Io(#[from] std::io::Error),
    #[error("json {0}")]
    Json(#[from] serde_json::Error),
    #[error("fps must be 30 or 60 (got {0})")]
    Fps(u32),
    #[error("aa_dpi must be 80..=400 (got {0})")]
    AaDpi(u32),
    #[error("margin_px must be even and 0..=240 (got {0})")]
    MarginPx(u32),
    #[error("wifi passphrase must be 8..=63 chars (got {0})")]
    Passphrase(usize),
}

impl Config {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.fps != 30 && self.fps != 60 {
            return Err(ConfigError::Fps(self.fps));
        }
        if !(80..=400).contains(&self.aa_dpi) {
            return Err(ConfigError::AaDpi(self.aa_dpi));
        }
        if self.margin_px > 240 || self.margin_px % 2 != 0 {
            return Err(ConfigError::MarginPx(self.margin_px));
        }
        if let Some(p) = &self.wifi_passphrase {
            if !(8..=63).contains(&p.len()) {
                return Err(ConfigError::Passphrase(p.len()));
            }
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Config {
        match std::fs::read(path) {
            Ok(b) if !b.is_empty() => serde_json::from_slice(&b).unwrap_or_else(|e| {
                tracing::warn!("{}: {e}; using defaults", path.display());
                Config::default()
            }),
            _ => Config::default(),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        let body = serde_json::to_vec_pretty(self)?;
        let tmp: PathBuf = path.with_extension("json.tmp");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Merge a partial JSON object (from the Web UI) onto the current config, then validate.
    pub fn apply_patch(&mut self, patch: &serde_json::Value) -> Result<(), ConfigError> {
        let mut cur = serde_json::to_value(&*self)?;
        if let (Some(c), Some(p)) = (cur.as_object_mut(), patch.as_object()) {
            for (k, v) in p {
                c.insert(k.clone(), v.clone());
            }
        }
        let next: Config = serde_json::from_value(cur)?;
        next.validate()?;
        *self = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_mg3() {
        let c = Config::default();
        assert_eq!(
            (c.screen_w, c.screen_h, c.fps, c.aa_dpi, c.margin_px),
            (800, 480, 30, 140, 80)
        );
        c.validate().unwrap();
    }

    #[test]
    fn save_then_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cp2aa-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        let c = Config {
            fps: 60,
            ..Config::default()
        };
        c.save(&p).unwrap();
        assert_eq!(Config::load(&p), c);
        assert_eq!(Config::load(&dir.join("absent.json")), Config::default());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn patch_merges_and_validates() {
        let mut c = Config::default();
        c.apply_patch(&serde_json::json!({"fps": 60, "aa_dpi": 160}))
            .unwrap();
        assert_eq!(c.fps, 60);
        assert_eq!(c.aa_dpi, 160);
        assert_eq!(c.screen_w, 800); // untouched
        assert!(c.apply_patch(&serde_json::json!({"fps": 45})).is_err());
        assert!(c.apply_patch(&serde_json::json!({"aa_dpi": 79})).is_err());
        assert!(c.apply_patch(&serde_json::json!({"aa_dpi": 401})).is_err());
        assert!(c
            .apply_patch(&serde_json::json!({"margin_px": 81}))
            .is_err());
        assert!(c
            .apply_patch(&serde_json::json!({"margin_px": 242}))
            .is_err());
        c.apply_patch(&serde_json::json!({"margin_px": 0})).unwrap();
        assert_eq!(c.margin_px, 0);
        c.apply_patch(&serde_json::json!({"margin_px": 100}))
            .unwrap();
        assert_eq!(c.margin_px, 100);
        assert_eq!(c.fps, 60); // rejected patch leaves config unchanged
        assert_eq!(c.aa_dpi, 160);
    }

    #[test]
    fn passphrase_bounds() {
        let mut c = Config::default();
        assert!(c
            .apply_patch(&serde_json::json!({"wifi_passphrase": "short"}))
            .is_err());
        c.apply_patch(&serde_json::json!({"wifi_passphrase": "goodpass123"}))
            .unwrap();
        assert_eq!(c.wifi_passphrase.as_deref(), Some("goodpass123"));
    }
}
