//! FunctionFS: the iPhone's vendor "iAP Interface" plus ep0 control-request handling, which is
//! where the head unit's Apple role-switch request (`0x40 / 0x51 / wValue=1`) arrives.

use bytes::{BufMut, BytesMut};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const DESCRIPTORS_MAGIC_V2: u32 = 3;
const STRINGS_MAGIC: u32 = 2;

pub mod flags {
    pub const HAS_FS_DESC: u32 = 1;
    pub const HAS_HS_DESC: u32 = 2;
    pub const HAS_MS_OS_DESC: u32 = 8;
    /// Deliver all control requests (incl. recipient=device vendor requests like Apple's 0x51).
    pub const ALL_CTRL_RECIP: u32 = 64;
    /// Also deliver setup requests while unconfigured (config 0).
    pub const CONFIG0_SETUP: u32 = 128;
}

pub const APPLE_ROLE_SWITCH_REQUEST: u8 = 0x51;
/// Apple "set available current" vendor request seen from chargers/head units.
pub const APPLE_CHARGE_REQUEST: u8 = 0x40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointSpec {
    pub address: u8,
    pub fs_max_packet: u16,
    pub hs_max_packet: u16,
}

#[derive(Debug, Clone)]
pub struct InterfaceSpec {
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub name: String,
    pub endpoints: Vec<EndpointSpec>,
}

impl InterfaceSpec {
    /// Apple's iAP2-over-USB interface as exposed by an iPhone.
    pub fn iap2() -> InterfaceSpec {
        InterfaceSpec {
            class: 0xFF,
            subclass: 0xF0,
            protocol: 0x00,
            name: "iAP Interface".into(),
            endpoints: vec![
                EndpointSpec {
                    address: 0x81,
                    fs_max_packet: 64,
                    hs_max_packet: 512,
                }, // ep1 IN
                EndpointSpec {
                    address: 0x02,
                    fs_max_packet: 64,
                    hs_max_packet: 512,
                }, // ep2 OUT
            ],
        }
    }

    fn put_descs(&self, b: &mut BytesMut, hs: bool) {
        b.put_u8(9);
        b.put_u8(4);
        b.put_u8(0); // bInterfaceNumber (kernel remaps)
        b.put_u8(0);
        b.put_u8(self.endpoints.len() as u8);
        b.put_u8(self.class);
        b.put_u8(self.subclass);
        b.put_u8(self.protocol);
        b.put_u8(1); // iInterface -> string 1
        for ep in &self.endpoints {
            b.put_u8(7);
            b.put_u8(5);
            b.put_u8(ep.address);
            b.put_u8(0x02); // bulk
            b.put_u16_le(if hs {
                ep.hs_max_packet
            } else {
                ep.fs_max_packet
            });
            b.put_u8(0);
        }
    }

    /// `usb_functionfs_descs_head_v2` + FS + HS descriptor sets.
    pub fn descriptors_blob(&self) -> Vec<u8> {
        let mut fs = BytesMut::new();
        self.put_descs(&mut fs, false);
        let mut hs = BytesMut::new();
        self.put_descs(&mut hs, true);
        let count = 1 + self.endpoints.len() as u32;
        let mut b = BytesMut::new();
        let total = 4 * 5 + fs.len() + hs.len();
        b.put_u32_le(DESCRIPTORS_MAGIC_V2);
        b.put_u32_le(total as u32);
        b.put_u32_le(
            flags::HAS_FS_DESC | flags::HAS_HS_DESC | flags::ALL_CTRL_RECIP | flags::CONFIG0_SETUP,
        );
        b.put_u32_le(count);
        b.put_u32_le(count);
        b.extend_from_slice(&fs);
        b.extend_from_slice(&hs);
        b.to_vec()
    }

    pub fn strings_blob(&self) -> Vec<u8> {
        let mut b = BytesMut::new();
        let total = 16 + 2 + self.name.len() + 1; // header(16) + lang code(2) + string + NUL
        b.put_u32_le(STRINGS_MAGIC);
        b.put_u32_le(total as u32);
        b.put_u32_le(1); // str_count
        b.put_u32_le(1); // lang_count
        b.put_u16_le(0x0409);
        b.extend_from_slice(self.name.as_bytes());
        b.put_u8(0);
        b.to_vec()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupRequest {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl SetupRequest {
    pub fn parse(b: &[u8; 8]) -> SetupRequest {
        SetupRequest {
            request_type: b[0],
            request: b[1],
            value: u16::from_le_bytes([b[2], b[3]]),
            index: u16::from_le_bytes([b[4], b[5]]),
            length: u16::from_le_bytes([b[6], b[7]]),
        }
    }
    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }
    pub fn is_vendor(&self) -> bool {
        self.request_type & 0x60 == 0x40
    }
    /// Apple CarPlay "switch to USB host mode": bmRequestType 0x40, bRequest 0x51, wValue 1.
    pub fn is_apple_role_switch(&self) -> bool {
        self.request_type == 0x40
            && self.request == APPLE_ROLE_SWITCH_REQUEST
            && self.value == 0x0001
            && self.length == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FfsEvent {
    Bind,
    Unbind,
    Enable,
    Disable,
    Setup(SetupRequest),
    Suspend,
    Resume,
    Unknown(u8),
}

pub const EVENT_SIZE: usize = 12;

impl FfsEvent {
    /// Parses one `struct usb_functionfs_event` (8-byte union + u8 type + 3 pad).
    pub fn parse(b: &[u8]) -> Option<FfsEvent> {
        if b.len() < EVENT_SIZE {
            return None;
        }
        Some(match b[8] {
            0 => FfsEvent::Bind,
            1 => FfsEvent::Unbind,
            2 => FfsEvent::Enable,
            3 => FfsEvent::Disable,
            4 => FfsEvent::Setup(SetupRequest::parse(b[0..8].try_into().ok()?)),
            5 => FfsEvent::Suspend,
            6 => FfsEvent::Resume,
            t => FfsEvent::Unknown(t),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupReply {
    /// OUT request: ACK the status stage (zero-length read).
    AckOut,
    /// IN request: send these bytes.
    Data(Vec<u8>),
    Stall,
}

/// Policy for vendor requests the MG3 sends to an "iPhone".
pub fn reply_for(s: &SetupRequest) -> SetupReply {
    if s.is_apple_role_switch() {
        return SetupReply::AckOut;
    }
    if s.request_type == 0xc0 && s.request == 0x53 {
        return SetupReply::Data([1, 0, 0, 0][..usize::from(s.length).min(4)].to_vec());
    }
    if s.request_type == 0xc0 && s.request == 0x45 {
        return SetupReply::Data(vec![1].into_iter().take(s.length as usize).collect());
    }
    if s.request_type == 0x40
        && s.request == APPLE_ROLE_SWITCH_REQUEST
        && s.value == 0
        && s.length == 0
    {
        return SetupReply::AckOut;
    }
    if s.request_type == 0x40 && s.request == APPLE_CHARGE_REQUEST {
        return SetupReply::AckOut;
    }
    SetupReply::Stall
}

pub fn reply_for_config(config: u8, s: &SetupRequest) -> SetupReply {
    if config == 2 {
        match (s.request_type, s.request, s.value) {
            (0x81, 6, 0x2200) => {
                return SetupReply::Data(
                    crate::device_profile::hid_report()
                        .into_iter()
                        .take(s.length as usize)
                        .collect(),
                )
            }
            (0x21, 0x0a, _) if s.length == 0 => return SetupReply::AckOut, // SET_IDLE
            _ => {}
        }
    }
    reply_for(s)
}

pub struct Ep0 {
    file: File,
    dir: PathBuf,
}

impl Ep0 {
    /// Opens `<dir>/ep0` and writes descriptors + strings (activates the function).
    pub fn open(dir: &Path, iface: &InterfaceSpec) -> io::Result<Ep0> {
        Self::open_blobs(dir, &iface.descriptors_blob(), &iface.strings_blob())
    }

    pub fn open_config(dir: &Path, config: u8) -> io::Result<Ep0> {
        Self::open_blobs(
            dir,
            &crate::device_profile::descriptors_blob(config),
            &crate::device_profile::strings_blob(),
        )
    }

    fn open_blobs(dir: &Path, descriptors: &[u8], strings: &[u8]) -> io::Result<Ep0> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("ep0"))?;
        file.write_all(descriptors)?;
        file.write_all(strings)?;
        Ok(Ep0 {
            file,
            dir: dir.to_path_buf(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn read_events(&mut self) -> io::Result<Vec<FfsEvent>> {
        if !self.poll(Duration::from_millis(200))? {
            return Ok(Vec::new());
        }
        let mut buf = [0u8; EVENT_SIZE * 4];
        let n = self.file.read(&mut buf)?;
        Ok(buf[..n]
            .chunks_exact(EVENT_SIZE)
            .filter_map(FfsEvent::parse)
            .collect())
    }

    pub fn poll(&self, timeout: Duration) -> io::Result<bool> {
        use std::os::fd::AsRawFd;
        let mut fd = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd points to one initialized pollfd for the duration of the call.
        let n = unsafe { libc::poll(&mut fd, 1, timeout.as_millis().min(i32::MAX as u128) as i32) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(e)
            };
        }
        if fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "FunctionFS ep0 disconnected",
            ));
        }
        Ok(fd.revents & libc::POLLIN != 0)
    }

    pub fn reply(&mut self, s: &SetupRequest, r: &SetupReply) -> io::Result<()> {
        match r {
            SetupReply::AckOut => {
                let mut b = vec![0u8; s.length as usize];
                use std::os::fd::AsRawFd;
                // A zero-byte read is a FunctionFS control ACK, not an ordinary empty-buffer
                // no-op. Issue the syscall explicitly, including when wLength is zero.
                // SAFETY: b is valid for b.len() bytes (zero-length pointers are not dereferenced).
                let n =
                    unsafe { libc::read(self.file.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            }
            // FunctionFS treats each write as a complete control data stage.
            SetupReply::Data(d) => {
                let d = &d[..d.len().min(usize::from(s.length))];
                let n = self.file.write(d)?;
                if n != d.len() {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                Ok(())
            }
            SetupReply::Stall => {
                let r = if s.is_in() {
                    self.file.read(&mut [0u8; 0]).map(|_| ())
                } else {
                    self.file.write(&[]).map(|_| ())
                };
                match r {
                    Err(e) if e.raw_os_error() == Some(libc::EL2HLT) => Ok(()),
                    other => other,
                }
            }
        }
    }
}

/// Keep every configuration ACTIVE and service the ep0 selected by the car.
pub struct Ep0Set(Vec<Ep0>);

impl Ep0Set {
    pub fn open(gadget: &crate::gadget::CarplayGadget, mount_prefix: &Path) -> io::Result<Self> {
        let mut eps = Vec::new();
        for config in 1..=4 {
            let dir = PathBuf::from(format!("{}-c{config}", mount_prefix.display()));
            mount_functionfs(&gadget.instance(config), &dir)?;
            eps.push(Ep0::open_config(&dir, config)?);
        }
        Ok(Self(eps))
    }

    pub fn poll_events(&mut self) -> io::Result<Vec<(u8, FfsEvent)>> {
        use std::os::fd::AsRawFd;
        let mut fds: Vec<_> = self
            .0
            .iter()
            .map(|ep| libc::pollfd {
                fd: ep.file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: fds is an initialized array, and poll cannot retain its pointer.
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 200) };
        if result < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok(Vec::new());
            }
            return Err(e);
        }
        let mut events = Vec::new();
        for (index, fd) in fds.iter().enumerate() {
            if fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!("ep0 config {} closed", index + 1),
                ));
            }
            if fd.revents & libc::POLLIN != 0 {
                for event in self.0[index].read_events()? {
                    events.push(((index + 1) as u8, event));
                }
            }
        }
        Ok(events)
    }

    pub fn reply(&mut self, config: u8, setup: &SetupRequest) -> io::Result<()> {
        let reply = reply_for_config(config, setup);
        self.0[usize::from(config) - 1].reply(setup, &reply)
    }
}

/// Mount functionfs instance `name` at `dir` (idempotent).
pub fn mount_functionfs(name: &str, dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    if dir.join("ep0").exists() {
        return Ok(());
    }
    match crate::sys::mount(name, dir, "functionfs", "") {
        Ok(()) => Ok(()),
        // Already mounted (e.g. a prior bring-up attempt left it): treat as success.
        Err(e) if e.raw_os_error() == Some(16) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_blob_layout() {
        let b = InterfaceSpec::iap2().descriptors_blob();
        assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), 3);
        assert_eq!(
            u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize,
            b.len()
        );
        let fl = u32::from_le_bytes(b[8..12].try_into().unwrap());
        assert_eq!(fl & flags::ALL_CTRL_RECIP, flags::ALL_CTRL_RECIP);
        assert_eq!(u32::from_le_bytes(b[12..16].try_into().unwrap()), 3);
        assert_eq!(&b[20..29], &[9, 4, 0, 0, 2, 0xff, 0xf0, 0, 1]);
        assert_eq!(&b[29..36], &[7, 5, 0x81, 2, 64, 0, 0]);
        assert_eq!(b.len(), 20 + 2 * 23);
    }

    #[test]
    fn strings_blob_layout() {
        let s = InterfaceSpec::iap2().strings_blob();
        assert_eq!(u32::from_le_bytes(s[0..4].try_into().unwrap()), 2);
        assert_eq!(
            u32::from_le_bytes(s[4..8].try_into().unwrap()) as usize,
            s.len()
        );
        assert_eq!(&s[16..18], &[0x09, 0x04]); // lang code 0x0409 LE
        assert_eq!(&s[18..], b"iAP Interface\0");
    }

    #[test]
    fn parses_role_switch_setup_event() {
        let raw = [0x40, 0x51, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 4, 0, 0, 0];
        let FfsEvent::Setup(s) = FfsEvent::parse(&raw).unwrap() else {
            panic!()
        };
        assert!(s.is_apple_role_switch());
        assert_eq!(reply_for(&s), SetupReply::AckOut);
        assert!(!SetupRequest { value: 0, ..s }.is_apple_role_switch());
    }

    #[test]
    fn vendor_policies() {
        let charge = SetupRequest {
            request_type: 0x40,
            request: 0x40,
            value: 500,
            index: 1600,
            length: 0,
        };
        assert_eq!(reply_for(&charge), SetupReply::AckOut);
        let q = SetupRequest {
            request_type: 0xC0,
            request: 0x52,
            value: 0,
            index: 0,
            length: 4,
        };
        assert_eq!(reply_for(&q), SetupReply::Stall);
        let std_req = SetupRequest {
            request_type: 0x80,
            request: 6,
            value: 0x0300,
            index: 0,
            length: 255,
        };
        assert_eq!(reply_for(&std_req), SetupReply::Stall);
        assert_eq!(FfsEvent::parse(&[0; 12]), Some(FfsEvent::Bind));
        assert_eq!(FfsEvent::parse(&[0; 11]), None);
    }

    #[test]
    fn role_capability_is_positive_and_respects_length() {
        let mut s = SetupRequest {
            request_type: 0xc0,
            request: 0x53,
            value: 0,
            index: 0,
            length: 4,
        };
        assert_eq!(reply_for(&s), SetupReply::Data(vec![1, 0, 0, 0]));
        s.length = 1;
        assert_eq!(reply_for(&s), SetupReply::Data(vec![1]));
        s.length = 0;
        assert_eq!(reply_for(&s), SetupReply::Data(vec![]));
        s.length = 255;
        assert_eq!(reply_for(&s), SetupReply::Data(vec![1, 0, 0, 0]));
    }

    #[test]
    fn hid_enumeration_requests_are_serviced_only_on_config_two() {
        let report = SetupRequest {
            request_type: 0x81,
            request: 6,
            value: 0x2200,
            index: 2,
            length: 255,
        };
        assert_eq!(
            reply_for_config(2, &report),
            SetupReply::Data(crate::device_profile::hid_report())
        );
        assert_eq!(reply_for_config(1, &report), SetupReply::Stall);
        let idle = SetupRequest {
            request_type: 0x21,
            request: 0x0a,
            value: 0,
            index: 2,
            length: 0,
        };
        assert_eq!(reply_for_config(2, &idle), SetupReply::AckOut);
    }
}
