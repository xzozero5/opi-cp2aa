//! `/boot/cp2aa-mode.txt` parser: selects what USB0 (Type-C) presents.
//!
//! Accepted forms (case-insensitive, `#` comments, CRLF from Windows editors):
//! `carplay`, `dev`, `mode=dev`, `mode: carplay`. Empty / missing file => `carplay`.

use serde::{Deserialize, Serialize};
use std::{fmt, io, path::Path, str::FromStr};

pub const DEFAULT_MODE_FILE: &str = "/boot/cp2aa-mode.txt";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UsbMode {
    /// Impersonate an iPhone (05ac:12a8) towards the MG3 head unit.
    #[default]
    CarPlay,
    /// Single-cable desk mode: RNDIS + NCM (192.168.66.1) + ACM serial.
    Dev,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ModeError {
    #[error("unknown USB mode {0:?} (expected `carplay` or `dev`)")]
    Unknown(String),
}

impl UsbMode {
    pub fn as_str(self) -> &'static str {
        match self {
            UsbMode::CarPlay => "carplay",
            UsbMode::Dev => "dev",
        }
    }

    /// Parse the full contents of a mode file.
    pub fn parse_config(contents: &str) -> Result<UsbMode, ModeError> {
        for raw in contents.lines() {
            let line = raw
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_start_matches('\u{feff}');
            if line.is_empty() {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            let value = match lower.split_once(['=', ':']) {
                Some((key, v)) if key.trim() == "mode" => v.trim(),
                Some(_) => continue, // some other key=value, ignore
                None => lower.as_str(),
            };
            let word = value.split_whitespace().next().unwrap_or("");
            if word.is_empty() {
                continue;
            }
            return word.parse();
        }
        Ok(UsbMode::CarPlay)
    }
}

impl FromStr for UsbMode {
    type Err = ModeError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().trim_matches('"').to_ascii_lowercase().as_str() {
            "carplay" | "cp" | "car" => Ok(UsbMode::CarPlay),
            "dev" | "debug" | "desk" => Ok(UsbMode::Dev),
            other => Err(ModeError::Unknown(other.to_string())),
        }
    }
}

impl fmt::Display for UsbMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Reads the mode file; anything unreadable or invalid falls back to `carplay` (logged).
pub fn read_mode_file(path: &Path) -> UsbMode {
    match std::fs::read_to_string(path) {
        Ok(s) => UsbMode::parse_config(&s).unwrap_or_else(|e| {
            tracing::warn!("{}: {e}; defaulting to carplay", path.display());
            UsbMode::CarPlay
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => UsbMode::CarPlay,
        Err(e) => {
            tracing::warn!("{}: {e}; defaulting to carplay", path.display());
            UsbMode::CarPlay
        }
    }
}

/// Atomic write (tmp + fsync + rename), preserving the explanatory header.
pub fn write_mode_file(path: &Path, mode: UsbMode) -> io::Result<()> {
    if !path.starts_with("/boot") {
        return write_mode_file_atomic(path, mode);
    }
    remount_boot("remount,rw")?;
    let result = write_mode_file_atomic(path, mode);
    let readonly = remount_boot("remount,ro");
    result.and(readonly)
}

fn remount_boot(options: &str) -> io::Result<()> {
    let result = std::process::Command::new("mount")
        .args(["-o", options, "/boot"])
        .status()?;
    if result.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("boot {options}: {result}")))
    }
}

fn write_mode_file_atomic(path: &Path, mode: UsbMode) -> io::Result<()> {
    use std::io::Write;
    let body = format!(
        "# OPi-CP2AA USB-C mode: `carplay` (MG3 head unit) or `dev` (USB-C desk link 192.168.66.1)\n\
         # Wi-Fi AP OPi-CP2AA (192.168.50.1) is always on in both modes.\n{}\n",
        mode.as_str()
    );
    let tmp = path.with_extension("txt.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_words() {
        assert_eq!(UsbMode::parse_config("carplay\n"), Ok(UsbMode::CarPlay));
        assert_eq!(UsbMode::parse_config("dev"), Ok(UsbMode::Dev));
        assert_eq!(UsbMode::parse_config("  DEV  \r\n"), Ok(UsbMode::Dev));
    }

    #[test]
    fn comments_and_blank_lines() {
        let s = "# header\n\n   # another\n dev # trailing comment\ncarplay\n";
        assert_eq!(UsbMode::parse_config(s), Ok(UsbMode::Dev));
    }

    #[test]
    fn key_value_forms() {
        assert_eq!(UsbMode::parse_config("mode=dev"), Ok(UsbMode::Dev));
        assert_eq!(
            UsbMode::parse_config("MODE = CarPlay"),
            Ok(UsbMode::CarPlay)
        );
        assert_eq!(UsbMode::parse_config("mode: dev\r\n"), Ok(UsbMode::Dev));
        assert_eq!(
            UsbMode::parse_config("foo=bar\nmode=\"dev\""),
            Ok(UsbMode::Dev)
        );
    }

    #[test]
    fn empty_defaults_to_carplay() {
        assert_eq!(UsbMode::parse_config(""), Ok(UsbMode::CarPlay));
        assert_eq!(
            UsbMode::parse_config("# only comments\n"),
            Ok(UsbMode::CarPlay)
        );
        assert_eq!(UsbMode::parse_config("\u{feff}\n"), Ok(UsbMode::CarPlay));
    }

    #[test]
    fn bom_and_unknown() {
        assert_eq!(UsbMode::parse_config("\u{feff}dev"), Ok(UsbMode::Dev));
        assert_eq!(
            UsbMode::parse_config("android"),
            Err(ModeError::Unknown("android".into()))
        );
    }

    #[test]
    fn write_then_read_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cp2aa-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("cp2aa-mode.txt");
        write_mode_file(&p, UsbMode::Dev).unwrap();
        assert_eq!(read_mode_file(&p), UsbMode::Dev);
        write_mode_file(&p, UsbMode::CarPlay).unwrap();
        assert_eq!(read_mode_file(&p), UsbMode::CarPlay);
        assert_eq!(read_mode_file(&dir.join("missing.txt")), UsbMode::CarPlay);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
