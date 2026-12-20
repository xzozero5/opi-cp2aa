//! Device-side libusb I/O for the Orange Pi Zero 2 USB-A / expansion host controllers:
//! detect an Android phone, run the AOA2 handshake, and open the accessory's bulk pipes while
//! strictly ignoring USB0 (`5100000.usb` / `5101000.usb` / `5101400.usb`, which belongs to the
//! CarPlay head unit).

use crate::aoa::{self, AccessoryIdentity};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum UsbError {
    #[error("usb: {0}")]
    Rusb(#[from] rusb::Error),
    #[error("no android phone found on the USB-A port")]
    NoPhone,
    #[error("accessory has no bulk endpoint pair")]
    NoBulkPair,
    #[error("AOA protocol version {0} too old (need >= 1)")]
    OldProtocol(u16),
}

/// True when `dev` sits on Allwinner H616 USB0 (`5100000.usb`, `5101000.usb`, `5101400.usb`),
/// which is wired to the Type-C CarPlay port connected to the car. We MUST NEVER send AOA vendor
/// control transfers to the car!
fn is_carplay_usb0(dev: &rusb::Device<rusb::GlobalContext>) -> (bool, Option<std::path::PathBuf>) {
    let ports = dev.port_numbers().unwrap_or_default();
    if ports.is_empty() {
        return (true, None); // root hub
    }
    let suffix = ports
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(".");
    let raw = std::path::PathBuf::from(format!(
        "/sys/bus/usb/devices/{}-{suffix}",
        dev.bus_number()
    ));
    let Ok(canon) = std::fs::canonicalize(&raw) else {
        return (false, None);
    };
    let on_usb0 = canon.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some("5100000.usb" | "5101000.usb" | "5101400.usb")
        )
    });
    (on_usb0, Some(canon))
}

/// A phone in AOA accessory mode (`18d1:2d00`..`2d05`), backed by `Arc<DeviceHandle>` so the
/// reader thread can keep a long-timeout `64 KiB` bulk IN read posted (never cancelling a transfer
/// mid-frame) while the writer sends GAL control/ACK/touch packets concurrently on `ep_out`.
#[derive(Clone)]
pub struct Accessory {
    inner: Arc<AccessoryInner>,
}

struct AccessoryInner {
    handle: rusb::DeviceHandle<rusb::GlobalContext>,
    iface: u8,
    ep_in: u8,
    ep_out: u8,
    desc: String,
}

impl Drop for AccessoryInner {
    fn drop(&mut self) {
        let _ = self.handle.release_interface(self.iface);
    }
}

pub enum ProbeOutcome {
    AccessoryOpen(Accessory),
    SwitchingToAccessory,
    NoPhone,
}

type DevKey = (u8, u8, u16, u16);

/// Ignore USB hubs, Linux root hubs, and USB Bluetooth dongles (e.g. TP-Link UB500 `2357:0604`,
/// ASUS USB-BT500 `0b05:190e`, Realtek `0bda:8771`, CSR `0a12:0001`, or Wireless Controller
/// class `0xE0`) so AOA2 probing never sends vendor requests to a Bluetooth adapter.
pub(crate) fn is_ignored_usb_device(class_code: u8, vid: u16, pid: u16) -> bool {
    class_code == 0x09
        || class_code == 0xE0
        || vid == 0x1d6b
        || matches!(
            (vid, pid),
            (0x2357, 0x0604) | (0x0b05, 0x190e) | (0x0bda, 0x8771) | (0x0a12, 0x0001)
        )
}

#[derive(Default)]
pub struct UsbProber {
    rejected: HashSet<DevKey>,
    transient_errors: HashMap<DevKey, (u8, Instant)>,
}

impl UsbProber {
    pub fn poll(&mut self, identity: &AccessoryIdentity) -> Result<ProbeOutcome, UsbError> {
        let list = rusb::devices()?;
        let mut present = HashSet::new();

        for dev in list.iter() {
            let (on_usb0, sysfs_path) = is_carplay_usb0(&dev);
            if on_usb0 {
                continue;
            }
            let Ok(dd) = dev.device_descriptor() else {
                continue;
            };
            if is_ignored_usb_device(dd.class_code(), dd.vendor_id(), dd.product_id()) {
                continue;
            }
            let key = (
                dev.bus_number(),
                dev.address(),
                dd.vendor_id(),
                dd.product_id(),
            );
            present.insert(key);

            if dd.vendor_id() == aoa::GOOGLE_VID && aoa::is_accessory_pid(dd.product_id()) {
                let acc = open_device_as_accessory(&dev, &dd, sysfs_path.as_deref())?;
                return Ok(ProbeOutcome::AccessoryOpen(acc));
            }
        }

        self.rejected.retain(|k| present.contains(k));
        self.transient_errors.retain(|k, _| present.contains(k));

        for dev in list.iter() {
            let (on_usb0, _) = is_carplay_usb0(&dev);
            if on_usb0 {
                continue;
            }
            let Ok(dd) = dev.device_descriptor() else {
                continue;
            };
            if is_ignored_usb_device(dd.class_code(), dd.vendor_id(), dd.product_id()) {
                continue;
            }
            let key = (
                dev.bus_number(),
                dev.address(),
                dd.vendor_id(),
                dd.product_id(),
            );
            if self.rejected.contains(&key) {
                continue;
            }
            if let Some((_, last)) = self.transient_errors.get(&key) {
                if last.elapsed() < Duration::from_secs(2) {
                    continue;
                }
            }

            match try_switch_device(&dev, identity) {
                Ok(true) => {
                    tracing::info!(
                        "aa-usb: {:04x}:{:04x} (bus {} addr {}) switched to AOA accessory mode",
                        dd.vendor_id(),
                        dd.product_id(),
                        dev.bus_number(),
                        dev.address()
                    );
                    return Ok(ProbeOutcome::SwitchingToAccessory);
                }
                Ok(false) => {
                    self.rejected.insert(key);
                }
                Err(e) => {
                    let count = self.transient_errors.get(&key).map_or(0, |(c, _)| *c) + 1;
                    if count >= 5 {
                        tracing::info!(
                            "aa-usb: {:04x}:{:04x} ignored after {count} failed AOA probes ({e})",
                            dd.vendor_id(),
                            dd.product_id()
                        );
                        self.transient_errors.remove(&key);
                        self.rejected.insert(key);
                    } else {
                        self.transient_errors.insert(key, (count, Instant::now()));
                    }
                }
            }
        }

        Ok(ProbeOutcome::NoPhone)
    }
}

fn try_switch_device(
    dev: &rusb::Device<rusb::GlobalContext>,
    identity: &AccessoryIdentity,
) -> Result<bool, UsbError> {
    let handle = dev.open()?;
    let mut proto = [0u8; 2];
    match handle.read_control(
        aoa::RT_GET_PROTOCOL,
        aoa::REQ_GET_PROTOCOL,
        0,
        0,
        &mut proto,
        Duration::from_millis(800),
    ) {
        Ok(2) => {}
        Ok(_) | Err(rusb::Error::Pipe | rusb::Error::NotSupported) => return Ok(false),
        Err(e) => return Err(e.into()),
    }
    let ver = aoa::protocol_version(&proto).unwrap_or(0);
    if ver < 1 {
        return Ok(false);
    }
    for req in identity.handshake().into_iter().skip(1) {
        handle.write_control(
            req.request_type,
            req.request,
            req.value,
            req.index,
            &req.data,
            Duration::from_millis(800),
        )?;
    }
    Ok(true)
}

fn open_device_as_accessory(
    dev: &rusb::Device<rusb::GlobalContext>,
    dd: &rusb::DeviceDescriptor,
    sysfs_path: Option<&std::path::Path>,
) -> Result<Accessory, UsbError> {
    if let Some(p) = sysfs_path {
        let _ = std::fs::write(p.join("power/control"), b"on");
    }
    let cfg = dev
        .active_config_descriptor()
        .or_else(|_| dev.config_descriptor(0))?;
    // Interface 0 is always the AOA bulk pipe (Interface 1 is ADB on 0x2d01).
    let iface = cfg
        .interfaces()
        .find(|i| i.number() == 0)
        .or_else(|| cfg.interfaces().next())
        .ok_or(UsbError::NoBulkPair)?;
    let alt = iface.descriptors().next().ok_or(UsbError::NoBulkPair)?;
    let mut ep_in = None;
    let mut ep_out = None;
    for ep in alt.endpoint_descriptors() {
        if ep.transfer_type() != rusb::TransferType::Bulk {
            continue;
        }
        match ep.direction() {
            rusb::Direction::In => ep_in = Some(ep.address()),
            rusb::Direction::Out => ep_out = Some(ep.address()),
        }
    }
    let (Some(ep_in), Some(ep_out)) = (ep_in, ep_out) else {
        return Err(UsbError::NoBulkPair);
    };
    let handle = dev.open()?;
    let n = alt.interface_number();
    let _ = handle.set_auto_detach_kernel_driver(true);
    handle.claim_interface(n)?;
    let desc = format!(
        "usb bus {} addr {} {:04x}:{:04x} iface {} in {:02x} out {:02x}",
        dev.bus_number(),
        dev.address(),
        dd.vendor_id(),
        dd.product_id(),
        n,
        ep_in,
        ep_out
    );
    Ok(Accessory {
        inner: Arc::new(AccessoryInner {
            handle,
            iface: n,
            ep_in,
            ep_out,
            desc,
        }),
    })
}

pub fn start_accessory_mode(identity: &AccessoryIdentity) -> Result<bool, UsbError> {
    let mut prober = UsbProber::default();
    match prober.poll(identity)? {
        ProbeOutcome::AccessoryOpen(_) => Ok(true),
        ProbeOutcome::SwitchingToAccessory => Ok(false),
        ProbeOutcome::NoPhone => Err(UsbError::NoPhone),
    }
}

pub fn open_accessory() -> Result<Accessory, UsbError> {
    let mut prober = UsbProber::default();
    match prober.poll(&AccessoryIdentity::default())? {
        ProbeOutcome::AccessoryOpen(acc) => Ok(acc),
        _ => Err(UsbError::NoPhone),
    }
}

impl Accessory {
    pub fn describe(&self) -> &str {
        &self.inner.desc
    }

    pub fn read(&self, buf: &mut [u8], timeout: Duration) -> Result<usize, UsbError> {
        match self.inner.handle.read_bulk(self.inner.ep_in, buf, timeout) {
            Ok(n) => Ok(n),
            Err(rusb::Error::Timeout) => Ok(0),
            Err(e) => Err(e.into()),
        }
    }

    pub fn write(&self, data: &[u8]) -> Result<(), UsbError> {
        let mut off = 0;
        while off < data.len() {
            let n = self.inner.handle.write_bulk(
                self.inner.ep_out,
                &data[off..],
                Duration::from_millis(2000),
            )?;
            if n == 0 {
                return Err(UsbError::Rusb(rusb::Error::Io));
            }
            off += n;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::is_ignored_usb_device;

    #[test]
    fn usb_prober_ignores_bluetooth_dongles_and_hubs_but_not_android_phones() {
        // TP-Link UB500 (RTL8761BU)
        assert!(is_ignored_usb_device(0xE0, 0x2357, 0x0604));
        assert!(is_ignored_usb_device(0x00, 0x2357, 0x0604));
        // ASUS USB-BT500, Realtek generic, CSR8510, any Wireless Controller class 0xE0
        assert!(is_ignored_usb_device(0x00, 0x0b05, 0x190e));
        assert!(is_ignored_usb_device(0x00, 0x0bda, 0x8771));
        assert!(is_ignored_usb_device(0xE0, 0x8087, 0x0029));
        // Hubs & root hubs
        assert!(is_ignored_usb_device(0x09, 0x0424, 0x4501));
        assert!(is_ignored_usb_device(0x00, 0x1d6b, 0x0002));
        // Android phones (OPPO Find N6, Google AOA2) must NOT be ignored
        assert!(!is_ignored_usb_device(0x00, 0x22d9, 0x2764));
        assert!(!is_ignored_usb_device(0x00, 0x18d1, 0x2d00));
    }
}
