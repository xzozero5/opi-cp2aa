//! `cp2aa-ctl`: small CLI for the appliance — switch USB mode, apply it now, OTA rollback, status.

use anyhow::{Context, Result};
use carplay_target::UsbMode;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::Command;

#[derive(Parser)]
#[command(name = "cp2aa-ctl", version)]
struct Cli {
    #[arg(long, default_value = carplay_target::mode::DEFAULT_MODE_FILE, global = true)]
    mode_file: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the current USB mode.
    Mode,
    /// Set USB mode (writes /boot/cp2aa-mode.txt). Use `apply` or reboot to take effect.
    UsbMode { mode: UsbMode },
    /// Rebuild the gadget now from the mode file (no reboot) via the OS helper.
    Apply,
    /// Roll back to the previous OTA daemon binary and restart.
    OtaRollback,
    /// Fetch the daemon status JSON from the local Web UI.
    Status {
        #[arg(long, default_value = "http://127.0.0.1:80")]
        url: String,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Mode => {
            println!("{}", carplay_target::mode::read_mode_file(&cli.mode_file));
        }
        Cmd::UsbMode { mode } => {
            carplay_target::mode::write_mode_file(&cli.mode_file, mode)
                .with_context(|| format!("writing {}", cli.mode_file.display()))?;
            println!("usb mode set to {mode}; run `cp2aa-ctl apply` or reboot");
        }
        Cmd::Apply => {
            let mode = carplay_target::mode::read_mode_file(&cli.mode_file);
            let status = Command::new("/usr/local/sbin/cp2aa-usb-mode")
                .arg(mode.as_str())
                .status()
                .context("running cp2aa-usb-mode")?;
            anyhow::ensure!(status.success(), "cp2aa-usb-mode exited with {status}");
            if mode == UsbMode::CarPlay {
                let _ = Command::new("systemctl")
                    .args(["restart", "cp2aa-daemon"])
                    .status();
            }
            println!("applied {mode}");
        }
        Cmd::OtaRollback => {
            let dir = PathBuf::from("/data/ota");
            let (cur, prev) = (dir.join("cp2aa-daemon"), dir.join("cp2aa-daemon.prev"));
            anyhow::ensure!(prev.exists(), "no previous OTA binary to roll back to");
            std::fs::rename(&cur, dir.join("cp2aa-daemon.bad")).ok();
            std::fs::copy(&prev, &cur).context("restoring previous daemon")?;
            let _ = Command::new("systemctl")
                .args(["restart", "cp2aa-daemon"])
                .status();
            println!("rolled back to previous daemon and restarted");
        }
        Cmd::Status { url } => {
            let out = Command::new("curl")
                .args(["-fsS", &format!("{url}/api/status")])
                .output();
            match out {
                Ok(o) if o.status.success() => print!("{}", String::from_utf8_lossy(&o.stdout)),
                _ => anyhow::bail!("could not reach {url} (is cp2aa-daemon running?)"),
            }
        }
    }
    Ok(())
}
