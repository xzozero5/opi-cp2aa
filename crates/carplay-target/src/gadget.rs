//! ConfigFS USB gadget for the `carplay` profile: an Apple iPhone device descriptor
//! (`05ac:12a8`, bcdDevice `0x0409`, "Apple Inc." / "iPhone") with a FunctionFS iAP2 interface.
//!
//! This presents the USB *identity* an iPhone uses so the head unit starts a CarPlay session. It
//! carries no Apple cryptographic secret — see the crate-level note and [`crate::airplay::fairplay`].
//!
//! The configfs write sequence is produced as a testable plan by [`CarplayGadget::plan`]; [`create`]
//! executes it and binds the result to the UDC.

use crate::sys::write_attr;
use std::io;
use std::path::{Path, PathBuf};

pub const CONFIGFS: &str = "/sys/kernel/config/usb_gadget";
pub const GADGET_NAME: &str = "cp2aa-carplay";
pub const FFS_INSTANCE: &str = "iap2";
pub const FFS_MOUNT: &str = "/dev/ffs-iap2";

/// Apple iPhone USB identity used for wired CarPlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppleIdentity {
    pub vendor_id: u16,
    pub product_id: u16,
    pub bcd_device: u16,
    pub bcd_usb: u16,
    pub manufacturer: String,
    pub product: String,
    pub serial: String,
}

impl Default for AppleIdentity {
    fn default() -> Self {
        AppleIdentity {
            vendor_id: 0x05ac,
            product_id: 0x12a8,
            bcd_device: 0x1001,
            bcd_usb: 0x0200,
            manufacturer: "Apple Inc.".into(),
            product: "iPhone".into(),
            serial: crate::runtime_config::UDID_40_HEX.into(),
        }
    }
}

/// One configfs mutation. `MkDir`/`Symlink` are structural; `Write` sets an attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    MkDir(PathBuf),
    Write(PathBuf, String),
    Symlink {
        target: PathBuf,
        link: PathBuf,
    },
    /// Bind to a UDC (write its name to `UDC`); empty unbinds.
    Bind(PathBuf, String),
}

pub struct CarplayGadget {
    pub root: PathBuf,
    pub name: String,
    pub identity: AppleIdentity,
    pub ffs_instance: String,
    pub config_label: String,
    pub max_power_ma: u16,
}

impl CarplayGadget {
    pub fn new() -> CarplayGadget {
        CarplayGadget {
            root: PathBuf::from(CONFIGFS),
            name: GADGET_NAME.into(),
            identity: AppleIdentity::default(),
            ffs_instance: FFS_INSTANCE.into(),
            config_label: "CarPlay".into(),
            max_power_ma: 500,
        }
    }

    pub fn with_serial(serial: impl Into<String>) -> CarplayGadget {
        let mut g = Self::new();
        g.identity.serial = serial.into();
        g
    }

    pub fn gadget_dir(&self) -> PathBuf {
        self.root.join(&self.name)
    }

    /// The ordered configfs write plan. FunctionFS descriptors are written separately to ep0
    /// (see [`crate::ffs`]) *after* the function dir exists but *before* `Bind`.
    pub fn plan(&self, _udc: &str) -> Vec<Step> {
        let g = self.gadget_dir();
        let id = &self.identity;
        let mut plan = vec![
            Step::MkDir(g.clone()),
            Step::Write(g.join("idVendor"), format!("{:#06x}", id.vendor_id)),
            Step::Write(g.join("idProduct"), format!("{:#06x}", id.product_id)),
            Step::Write(g.join("bcdDevice"), format!("{:#06x}", id.bcd_device)),
            Step::Write(g.join("bcdUSB"), format!("{:#06x}", id.bcd_usb)),
            Step::Write(g.join("bDeviceClass"), "0".into()),
            Step::Write(g.join("bDeviceSubClass"), "0".into()),
            Step::Write(g.join("bDeviceProtocol"), "0".into()),
            Step::MkDir(g.join("strings").join("0x409")),
            Step::Write(
                g.join("strings").join("0x409").join("manufacturer"),
                id.manufacturer.clone(),
            ),
            Step::Write(
                g.join("strings").join("0x409").join("product"),
                id.product.clone(),
            ),
            Step::Write(
                g.join("strings").join("0x409").join("serialnumber"),
                id.serial.clone(),
            ),
        ];
        for (index, label) in crate::device_profile::CONFIG_LABELS.iter().enumerate() {
            let number = index + 1;
            let cfg = g.join(format!("configs/c.{number}"));
            plan.push(Step::MkDir(cfg.join("strings/0x409")));
            plan.push(Step::Write(
                cfg.join("strings/0x409/configuration"),
                (*label).into(),
            ));
            plan.push(Step::Write(
                cfg.join("MaxPower"),
                self.max_power_ma.to_string(),
            ));
            plan.push(Step::Write(cfg.join("bmAttributes"), "0xc0".into()));
            if number == 2 {
                let audio = g.join("functions/uac1.cp2aa");
                plan.push(Step::MkDir(audio.clone()));
                for (name, value) in [
                    ("c_chmask", "3"),
                    ("c_ssize", "2"),
                    (
                        "c_srate",
                        "8000,11025,12000,16000,22050,24000,32000,44100,48000",
                    ),
                    ("p_chmask", "0"),
                ] {
                    plan.push(Step::Write(audio.join(name), value.into()));
                }
                plan.push(Step::Symlink {
                    target: audio,
                    link: cfg.join("uac1.cp2aa"),
                });
            }
            let name = self.instance(number as u8);
            let func = g.join("functions").join(format!("ffs.{name}"));
            plan.push(Step::MkDir(func.clone()));
            plan.push(Step::Symlink {
                target: func,
                link: cfg.join(format!("ffs.{name}")),
            });
        }
        plan
    }

    pub fn instance(&self, config: u8) -> String {
        format!("{}-c{config}", self.ffs_instance)
    }

    /// Execute the plan (create dirs/attrs/symlink). Does NOT bind the UDC or write ep0 descriptors.
    pub fn create(&self, udc: &str) -> io::Result<()> {
        self.remove()?;
        for step in self.plan(udc) {
            exec_step(&step)?;
        }
        Ok(())
    }

    pub fn bind(&self, udc: &str) -> io::Result<()> {
        exec_step(&Step::Bind(self.gadget_dir().join("UDC"), udc.to_string()))
    }

    pub fn unbind(&self) -> io::Result<()> {
        exec_step(&Step::Bind(self.gadget_dir().join("UDC"), String::new()))
    }

    /// Configfs objects must be removed in dependency order; ordinary recursive removal cannot
    /// delete kernel-owned attribute files. Only our named gadget is touched.
    pub fn remove(&self) -> io::Result<()> {
        let g = self.gadget_dir();
        if !g.exists() {
            return Ok(());
        }
        if !std::fs::read_to_string(g.join("UDC"))?.trim().is_empty() {
            self.unbind()?;
        }
        for config in std::fs::read_dir(g.join("configs"))? {
            let config = config?.path();
            for entry in std::fs::read_dir(&config)? {
                let entry = entry?;
                if entry.file_type()?.is_symlink() {
                    std::fs::remove_file(entry.path())?;
                }
            }
            remove_children(&config.join("strings"))?;
            std::fs::remove_dir(config)?;
        }
        // Mounts are named after this gadget's instance prefix, never the desk gadget.
        for config in 1..=4 {
            let mount = PathBuf::from(format!("{FFS_MOUNT}-c{config}"));
            if is_mountpoint(&mount) {
                crate::sys::umount(&mount)?;
            }
        }
        let old_mount = Path::new(FFS_MOUNT);
        if is_mountpoint(old_mount) {
            crate::sys::umount(old_mount)?;
        }
        remove_children(&g.join("functions"))?;
        remove_children(&g.join("strings"))?;
        std::fs::remove_dir(g)
    }
}

fn remove_children(parent: &Path) -> io::Result<()> {
    for child in std::fs::read_dir(parent)? {
        std::fs::remove_dir(child?.path())?;
    }
    Ok(())
}

impl Default for CarplayGadget {
    fn default() -> Self {
        Self::new()
    }
}

fn exec_step(step: &Step) -> io::Result<()> {
    match step {
        Step::MkDir(p) => std::fs::create_dir_all(p),
        Step::Write(p, v) => write_attr(p, v),
        Step::Symlink { target, link } => {
            if link.exists() {
                return Ok(());
            }
            std::os::unix::fs::symlink(target, link)
        }
        Step::Bind(p, v) => write_attr(p, v),
    }
}

/// Mount configfs if it is not already mounted.
pub fn ensure_configfs() -> io::Result<()> {
    // systemd (sys-kernel-config.mount) normally mounts configfs at /sys/kernel/config already,
    // so a blind mount here races it and fails with EBUSY. Mount only if it is not a mountpoint,
    // and tolerate EBUSY if we lost the race.
    let configfs_root = Path::new("/sys/kernel/config");
    if !is_mountpoint(configfs_root) {
        match crate::sys::mount("none", configfs_root, "configfs", "") {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(16) => {} // EBUSY: already mounted
            Err(e) => return Err(e),
        }
    }
    // The usb_gadget/ directory only appears once libcomposite is loaded; in carplay mode nothing
    // else loads it, so pull it in here (idempotent). Failure is non-fatal — create() reports a
    // clearer error if the directory is still missing.
    if !Path::new(CONFIGFS).exists() {
        let _ = std::process::Command::new("modprobe")
            .arg("libcomposite")
            .status();
    }
    Ok(())
}

/// True if `target` is itself a mount point (its device differs from its parent's).
fn is_mountpoint(target: &Path) -> bool {
    let t = target.to_string_lossy();
    std::fs::read_to_string("/proc/self/mounts")
        .map(|m| {
            m.lines()
                .any(|l| l.split_whitespace().nth(1) == Some(t.as_ref()))
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_identity_defaults() {
        let id = AppleIdentity::default();
        assert_eq!(
            (id.vendor_id, id.product_id, id.bcd_device),
            (0x05ac, 0x12a8, 0x1001)
        );
        assert_eq!(id.product, "iPhone");
    }

    #[test]
    fn plan_order_and_contents() {
        let g = CarplayGadget::new();
        let plan = g.plan("5100000.usb");
        // first step creates the gadget dir
        assert!(matches!(&plan[0], Step::MkDir(p) if p.ends_with("cp2aa-carplay")));
        // ids are written as Apple's
        let writes: Vec<(&std::path::Path, &str)> = plan
            .iter()
            .filter_map(|s| {
                if let Step::Write(p, v) = s {
                    Some((p.as_path(), v.as_str()))
                } else {
                    None
                }
            })
            .collect();
        assert!(writes
            .iter()
            .any(|(p, v)| p.ends_with("idVendor") && *v == "0x05ac"));
        assert!(writes
            .iter()
            .any(|(p, v)| p.ends_with("idProduct") && *v == "0x12a8"));
        assert!(writes
            .iter()
            .any(|(p, v)| p.ends_with("product") && *v == "iPhone"));
        // function is symlinked into the config
        assert!(plan.iter().any(|s| matches!(s, Step::Symlink { link, .. } if link.to_string_lossy().contains("configs/c.1/ffs.iap2-c1"))));
        // the plan itself never binds a UDC (caller does that after ep0 descriptors)
        assert!(!plan.iter().any(|s| matches!(s, Step::Bind(..))));
        // mkdir of the ffs function precedes the symlink that references it
        let func_dir = plan.iter().position(|s| matches!(s, Step::MkDir(p) if p.to_string_lossy().contains("functions/ffs.iap2-c1"))).unwrap();
        let link = plan
            .iter()
            .position(|s| matches!(s, Step::Symlink { .. }))
            .unwrap();
        assert!(func_dir < link);
        let audio = plan
            .iter()
            .position(
                |s| matches!(s, Step::Symlink { link, .. } if link.ends_with("c.2/uac1.cp2aa")),
            )
            .unwrap();
        let hid = plan
            .iter()
            .position(
                |s| matches!(s, Step::Symlink { link, .. } if link.ends_with("c.2/ffs.iap2-c2")),
            )
            .unwrap();
        assert!(audio < hid, "audio must allocate interfaces before HID");
    }
}
