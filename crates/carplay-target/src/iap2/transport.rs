//! Full-duplex USB transports for iAP2 + the pump loop that drives [`Iap2Device`].
//!
//! * [`HostBulk`]: after the role switch we are USB host; the head unit exposes a vendor interface
//!   (class 0xFF, subclass 0xF0) with a bulk IN/OUT pair, opened through libusb with a dedicated
//!   continuous `ep_in` reader thread (`cp2aa-iap2-rx`) so `ep_in` (`0x81`) is never starved while
//!   `ep_out` (`0x01`) is transmitting or riding through a post-auth head-unit busy window.
//! * [`GadgetEndpoints`]: before the switch the head unit may talk iAP2 to our FunctionFS
//!   interface (`ep1` IN, `ep2` OUT).

use super::session::{
    coalesce_pure_acks, frame_carries_ack, hex, is_pure_ack_frame, Iap2Device, Iap2Event, Output,
};
use crate::bringup::carplog_deferred;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

static WIRE_LOG_COUNT: AtomicUsize = AtomicUsize::new(0);

fn log_wire_frame(dir: &str, bytes: &[u8]) {
    let idx = WIRE_LOG_COUNT.fetch_add(1, Ordering::Relaxed);
    if idx < 64 {
        let head = &bytes[..bytes.len().min(40)];
        let summary = if bytes.len() >= 9 && bytes[..2] == [0xff, 0x5a] {
            format!(
                "ctrl=0x{:02x} seq=0x{:02x} ack=0x{:02x} sess={}",
                bytes[4], bytes[5], bytes[6], bytes[7]
            )
        } else if bytes == super::link::DETECT {
            "DETECT".to_string()
        } else {
            "RAW".to_string()
        };
        carplog_deferred(format!(
            "iap2 {dir} len={} {summary} hex={}",
            bytes.len(),
            hex(head)
        ));
    }
}

pub trait Iap2Io: Send {
    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize>;
    fn try_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read(buf, Duration::ZERO)
    }
    fn write(&mut self, data: &[u8]) -> io::Result<()>;
    /// Write `data`, returning `Ok(true)` if delivered or `Ok(false)` on a transient USB NAK
    /// (`Timeout` / `Pipe`) so the caller can keep servicing `ep_in` and retry via `Iap2Device`.
    fn write_outcome(&mut self, data: &[u8]) -> io::Result<bool> {
        self.write(data).map(|()| true)
    }
    fn describe(&self) -> String;
}

pub const IAP2_CLASS: u8 = 0xFF;
pub const IAP2_SUBCLASS: u8 = 0xF0;

pub struct HostBulk {
    handle: Arc<rusb::DeviceHandle<rusb::GlobalContext>>,
    rx: Receiver<io::Result<Vec<u8>>>,
    rx_spill: Vec<u8>,
    stop_rx: Arc<AtomicBool>,
    iface: u8,
    ep_out: u8,
    consec_nak: u32,
    desc: String,
}

impl HostBulk {
    pub fn open_first() -> anyhow::Result<HostBulk> {
        WIRE_LOG_COUNT.store(0, Ordering::Relaxed);
        for dev in rusb::devices()?.iter() {
            // The Android phone is on a different host controller. Only USB0 can be the car.
            let ports = dev.port_numbers().unwrap_or_default();
            if ports.is_empty() {
                continue;
            }
            let suffix = ports
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(".");
            let path = std::path::PathBuf::from(format!(
                "/sys/bus/usb/devices/{}-{suffix}",
                dev.bus_number()
            ));
            let Ok(path) = std::fs::canonicalize(path) else {
                continue;
            };
            if !path.components().any(|c| {
                matches!(
                    c.as_os_str().to_str(),
                    Some("5101000.usb" | "5101400.usb" | "5100000.usb")
                )
            }) {
                continue;
            }
            let dd = match dev.device_descriptor() {
                Ok(d) => d,
                Err(_) => continue,
            };
            if dd.class_code() == 0x09 {
                continue;
            }
            let cfg = match dev
                .active_config_descriptor()
                .or_else(|_| dev.config_descriptor(0))
            {
                Ok(c) => c,
                Err(_) => continue,
            };
            for iface in cfg.interfaces() {
                for alt in iface.descriptors() {
                    if alt.class_code() != IAP2_CLASS || alt.sub_class_code() != IAP2_SUBCLASS {
                        continue;
                    }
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
                        continue;
                    };
                    let handle = dev.open()?;
                    // Prevent Linux autosuspend on both the car device and any internal head-unit hub.
                    let _ = std::fs::write(path.join("power/control"), b"on");
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::write(parent.join("power/control"), b"on");
                    }
                    let n = alt.interface_number();
                    let _ = handle.set_auto_detach_kernel_driver(true);
                    handle.claim_interface(n)?;
                    if alt.setting_number() != 0 {
                        handle.set_alternate_setting(n, alt.setting_number())?;
                    }
                    let desc = format!(
                        "host bus {} addr {} {:04x}:{:04x} iface {} in {:02x} out {:02x}",
                        dev.bus_number(),
                        dev.address(),
                        dd.vendor_id(),
                        dd.product_id(),
                        n,
                        ep_in,
                        ep_out
                    );
                    let handle = Arc::new(handle);
                    let stop_rx = Arc::new(AtomicBool::new(false));
                    let (tx, rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(64);
                    let rx_handle = handle.clone();
                    let rx_stop = stop_rx.clone();
                    std::thread::Builder::new()
                        .name("cp2aa-iap2-rx".into())
                        .spawn(move || {
                            let mut buf = vec![0u8; 16384];
                            while !rx_stop.load(Ordering::Relaxed) {
                                match rx_handle.read_bulk(
                                    ep_in,
                                    &mut buf,
                                    Duration::from_millis(250),
                                ) {
                                    Ok(0) | Err(rusb::Error::Timeout) => continue,
                                    Ok(len) => {
                                        if tx.send(Ok(buf[..len].to_vec())).is_err() {
                                            break;
                                        }
                                    }
                                    Err(rusb::Error::Pipe) => {
                                        let _ = rx_handle.clear_halt(ep_in);
                                    }
                                    Err(rusb::Error::Interrupted) => continue,
                                    Err(e) => {
                                        let _ = tx.send(Err(io::Error::other(e)));
                                        break;
                                    }
                                }
                            }
                        })?;
                    return Ok(HostBulk {
                        handle,
                        rx,
                        rx_spill: Vec::new(),
                        stop_rx,
                        iface: n,
                        ep_out,
                        consec_nak: 0,
                        desc,
                    });
                }
            }
        }
        anyhow::bail!("no USB device with an iAP2 interface (ff/f0) found")
    }

    fn copy_from_chunk(&mut self, chunk: Vec<u8>, buf: &mut [u8]) -> usize {
        let n = chunk.len().min(buf.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        if chunk.len() > n {
            self.rx_spill.extend_from_slice(&chunk[n..]);
        }
        n
    }
}

impl Drop for HostBulk {
    fn drop(&mut self) {
        self.stop_rx.store(true, Ordering::Relaxed);
        let _ = self.handle.release_interface(self.iface);
    }
}

impl Iap2Io for HostBulk {
    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        if !self.rx_spill.is_empty() {
            let n = self.rx_spill.len().min(buf.len());
            buf[..n].copy_from_slice(&self.rx_spill[..n]);
            self.rx_spill.drain(..n);
            return Ok(n);
        }
        if timeout.is_zero() {
            return self.try_read(buf);
        }
        match self.rx.recv_timeout(timeout) {
            Ok(Ok(chunk)) => Ok(self.copy_from_chunk(chunk, buf)),
            Ok(Err(e)) => Err(e),
            Err(RecvTimeoutError::Timeout) => Ok(0),
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "iap2 bulk IN reader ended",
            )),
        }
    }

    fn try_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.rx_spill.is_empty() {
            let n = self.rx_spill.len().min(buf.len());
            buf[..n].copy_from_slice(&self.rx_spill[..n]);
            self.rx_spill.drain(..n);
            return Ok(n);
        }
        match self.rx.try_recv() {
            Ok(Ok(chunk)) => Ok(self.copy_from_chunk(chunk, buf)),
            Ok(Err(e)) => Err(e),
            Err(mpsc::TryRecvError::Empty) => Ok(0),
            Err(mpsc::TryRecvError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "iap2 bulk IN reader ended",
            )),
        }
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        if self.write_outcome(data)? {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "iap2 bulk OUT timed out",
            ))
        }
    }

    fn write_outcome(&mut self, data: &[u8]) -> io::Result<bool> {
        let mut off = 0;
        while off < data.len() {
            match self
                .handle
                .write_bulk(self.ep_out, &data[off..], Duration::from_millis(200))
            {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    if self.consec_nak > 0 {
                        carplog_deferred(format!(
                            "iap2 bulk OUT recovered after {} NAK(s) len={}",
                            self.consec_nak,
                            data.len()
                        ));
                        self.consec_nak = 0;
                    }
                    off += n;
                }
                Err(rusb::Error::Pipe) => {
                    self.consec_nak = self.consec_nak.saturating_add(1);
                    let _ = self.handle.clear_halt(self.ep_out);
                    tracing::warn!(
                        consec_nak = self.consec_nak,
                        len = data.len() - off,
                        "iap2 bulk OUT STALL; cleared halt and deferring retry"
                    );
                    if self.consec_nak <= 6 {
                        carplog_deferred(format!(
                            "iap2 bulk OUT STALL #{}; clear_halt len={}",
                            self.consec_nak,
                            data.len() - off
                        ));
                    }
                    return Ok(false);
                }
                Err(rusb::Error::Timeout) => {
                    self.consec_nak = self.consec_nak.saturating_add(1);
                    if self.consec_nak % 4 == 0 {
                        let _ = self.handle.clear_halt(self.ep_out);
                    }
                    if self.consec_nak == 1 || self.consec_nak % 4 == 0 {
                        tracing::warn!(
                            consec_nak = self.consec_nak,
                            len = data.len() - off,
                            "iap2 bulk OUT transient NAK (200ms); keeping ep_in active"
                        );
                        if self.consec_nak <= 12 {
                            carplog_deferred(format!(
                                "iap2 bulk OUT NAK #{} len={}",
                                self.consec_nak,
                                data.len() - off
                            ));
                        }
                    }
                    return Ok(false);
                }
                Err(e) => return Err(io::Error::other(e)),
            }
        }
        Ok(true)
    }

    fn describe(&self) -> String {
        self.desc.clone()
    }
}

pub struct GadgetEndpoints {
    tx: std::fs::File,
    rx: Receiver<io::Result<Vec<u8>>>,
    desc: String,
}

impl GadgetEndpoints {
    pub fn open(ffs_dir: &std::path::Path) -> io::Result<GadgetEndpoints> {
        let tx = std::fs::OpenOptions::new()
            .write(true)
            .open(ffs_dir.join("ep1"))?;
        let mut rx_file = std::fs::OpenOptions::new()
            .read(true)
            .open(ffs_dir.join("ep2"))?;
        let (s, r) = mpsc::channel();
        std::thread::Builder::new()
            .name("ffs-ep2".into())
            .spawn(move || {
                let mut buf = vec![0u8; 16384];
                loop {
                    let res = rx_file.read(&mut buf).map(|n| buf[..n].to_vec());
                    let stop = res.is_err();
                    if s.send(res).is_err() || stop {
                        break;
                    }
                }
            })?;
        Ok(GadgetEndpoints {
            tx,
            rx: r,
            desc: format!("gadget {}", ffs_dir.display()),
        })
    }
}

impl Iap2Io for GadgetEndpoints {
    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        if timeout.is_zero() {
            return self.try_read(buf);
        }
        match self.rx.recv_timeout(timeout) {
            Ok(Ok(v)) => {
                let n = v.len().min(buf.len());
                buf[..n].copy_from_slice(&v[..n]);
                Ok(n)
            }
            Ok(Err(e)) => Err(e),
            Err(RecvTimeoutError::Timeout) => Ok(0),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ep2 reader ended",
            )),
        }
    }
    fn try_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.rx.try_recv() {
            Ok(Ok(v)) => {
                let n = v.len().min(buf.len());
                buf[..n].copy_from_slice(&v[..n]);
                Ok(n)
            }
            Ok(Err(e)) => Err(e),
            Err(mpsc::TryRecvError::Empty) => Ok(0),
            Err(mpsc::TryRecvError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ep2 reader ended",
            )),
        }
    }
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.tx.write_all(data)
    }
    fn describe(&self) -> String {
        self.desc.clone()
    }
}

fn drain_available_rx(
    io: &mut dyn Iap2Io,
    dev: &mut Iap2Device,
    rx_buf: &mut [u8],
    queue: &mut VecDeque<Output>,
) -> io::Result<()> {
    loop {
        let n = io.try_read(rx_buf)?;
        if n == 0 {
            break;
        }
        log_wire_frame("rx", &rx_buf[..n]);
        for extra in dev.on_bytes(&rx_buf[..n]) {
            queue.push_back(extra);
        }
    }
    Ok(())
}

/// Flush `outputs` onto `io`, draining any concurrently received `ep_in` packets first,
/// coalescing redundant 9-byte pure ACKs into subsequent `ACK`-bearing packets, and treating
/// transient Bulk OUT NAKs as non-fatal resends via [`Iap2Device::on_send_nak`].
pub fn flush_outputs(
    io: &mut dyn Iap2Io,
    dev: &mut Iap2Device,
    rx_buf: &mut [u8],
    mut outputs: Vec<Output>,
    on_event: &mut impl FnMut(Iap2Event),
) -> io::Result<()> {
    coalesce_pure_acks(&mut outputs);
    let mut queue = VecDeque::from(outputs);
    let mut last_tx_at: Option<Instant> = None;
    while let Some(o) = queue.pop_front() {
        match o {
            Output::Send(b) => {
                drain_available_rx(io, dev, rx_buf, &mut queue)?;
                if is_pure_ack_frame(&b)
                    && queue
                        .iter()
                        .any(|next| matches!(next, Output::Send(nb) if frame_carries_ack(nb)))
                {
                    continue;
                }
                if let Some(prev) = last_tx_at {
                    let spacing = Duration::from_millis(dev.ack_spacing_ms());
                    while prev.elapsed() < spacing {
                        let rem = spacing
                            .saturating_sub(prev.elapsed())
                            .min(Duration::from_millis(10));
                        let n = io.read(rx_buf, rem)?;
                        if n > 0 {
                            log_wire_frame("rx", &rx_buf[..n]);
                            for extra in dev.on_bytes(&rx_buf[..n]) {
                                queue.push_back(extra);
                            }
                        }
                    }
                    if is_pure_ack_frame(&b)
                        && queue
                            .iter()
                            .any(|next| matches!(next, Output::Send(nb) if frame_carries_ack(nb)))
                    {
                        continue;
                    }
                }
                log_wire_frame("tx", &b);
                if io.write_outcome(&b)? {
                    last_tx_at = Some(Instant::now());
                } else {
                    dev.on_send_nak(&b);
                    // Yield back to `pump` immediately so `ep_in` stays drained while the head
                    // unit finishes its busy window; remaining events in `queue` are still emitted.
                    while let Some(rem) = queue.pop_front() {
                        if let Output::Event(e) = rem {
                            on_event(e);
                        }
                    }
                    return Ok(());
                }
            }
            Output::Event(e) => on_event(e),
        }
    }
    Ok(())
}

/// Runs the iAP2 device state machine on `io` until `stop` is set or the USB device disconnects.
pub fn pump(
    io: &mut dyn Iap2Io,
    dev: &mut Iap2Device,
    stop: Arc<AtomicBool>,
    mut on_event: impl FnMut(Iap2Event),
) -> io::Result<()> {
    let mut buf = vec![0u8; 16384];
    tracing::info!("iap2: pump started on {}", io.describe());
    while !stop.load(Ordering::Relaxed) {
        let n = io.read(&mut buf, Duration::from_millis(80))?;
        let mut outputs = Vec::new();
        if n > 0 {
            log_wire_frame("rx", &buf[..n]);
            outputs.extend(dev.on_bytes(&buf[..n]));
            // Drain any back-to-back packets queued by `cp2aa-iap2-rx` before transmitting.
            loop {
                let extra_n = io.try_read(&mut buf)?;
                if extra_n == 0 {
                    break;
                }
                log_wire_frame("rx", &buf[..extra_n]);
                outputs.extend(dev.on_bytes(&buf[..extra_n]));
            }
        }
        outputs.extend(dev.tick());
        flush_outputs(io, dev, &mut buf, outputs, &mut on_event)?;
        if dev.state() == super::Iap2State::Failed {
            return Err(io::Error::other("iAP2 link failed"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iap2::{
        control::{msg, Message, Param},
        link::{ctrl, Packet, SessionDef, SyncPayload},
        Iap2State,
    };
    use bytes::Bytes;

    struct MockCarIo {
        rx_chunks: VecDeque<Vec<u8>>,
        tx_frames: Vec<Vec<u8>>,
        nak_next_writes: usize,
    }

    impl Iap2Io for MockCarIo {
        fn read(&mut self, buf: &mut [u8], _timeout: Duration) -> io::Result<usize> {
            self.try_read(buf)
        }
        fn try_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(chunk) = self.rx_chunks.pop_front() else {
                return Ok(0);
            };
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            Ok(n)
        }
        fn write(&mut self, data: &[u8]) -> io::Result<()> {
            self.tx_frames.push(data.to_vec());
            Ok(())
        }
        fn write_outcome(&mut self, data: &[u8]) -> io::Result<bool> {
            if self.nak_next_writes > 0 {
                self.nak_next_writes -= 1;
                return Ok(false);
            }
            self.tx_frames.push(data.to_vec());
            Ok(true)
        }
        fn describe(&self) -> String {
            "mock-car".into()
        }
    }

    #[test]
    fn transient_bulk_out_nak_keeps_pump_alive_and_delivers_power_update_after_busy_window() {
        let mut dev = Iap2Device::with_options(0x00, [3; 32], 1000, false, false);
        let syn = Packet {
            control: ctrl::SYN,
            seq: 0x10,
            ack: 0,
            session: 0,
            payload: SyncPayload {
                sessions: vec![SessionDef {
                    id: 1,
                    kind: 0,
                    version: 2,
                }],
                ..Default::default()
            }
            .encode(),
        }
        .encode();
        let syn_ack_out = dev.on_bytes(&syn);
        let syn_ack_seq = syn_ack_out
            .iter()
            .find_map(|o| match o {
                Output::Send(b) => Some(Packet::decode(b).unwrap().0.seq),
                _ => None,
            })
            .unwrap();
        let ack_syn = Packet {
            control: ctrl::ACK,
            seq: 0x10,
            ack: syn_ack_seq,
            session: 0,
            payload: Bytes::new(),
        }
        .encode();
        let id_start_out = dev.on_bytes(&ack_syn);
        let id_seq = id_start_out
            .iter()
            .find_map(|o| match o {
                Output::Send(b) => Some(Packet::decode(b).unwrap().0.seq),
                _ => None,
            })
            .unwrap();
        let ident = Packet {
            control: ctrl::ACK,
            seq: 0x11,
            ack: id_seq,
            session: 1,
            payload: Message::new(msg::IDENTIFICATION_INFORMATION)
                .with(Param::new(7, vec![0xae, 0x01]))
                .encode(),
        }
        .encode();
        let id_acc_out = dev.on_bytes(&ident);
        let id_acc_seq = id_acc_out
            .iter()
            .find_map(|o| match o {
                Output::Send(b) => Some(Packet::decode(b).unwrap().0.seq),
                _ => None,
            })
            .unwrap();
        let cert_req_out = dev.on_bytes(
            &Packet {
                control: ctrl::ACK,
                seq: 0x11,
                ack: id_acc_seq,
                session: 0,
                payload: Bytes::new(),
            }
            .encode(),
        );
        let cert_req_seq = cert_req_out
            .iter()
            .find_map(|o| match o {
                Output::Send(b) => Some(Packet::decode(b).unwrap().0.seq),
                _ => None,
            })
            .unwrap();
        let chal_out = dev.on_bytes(
            &Packet {
                control: ctrl::ACK,
                seq: 0x12,
                ack: cert_req_seq,
                session: 1,
                payload: Message::new(msg::AUTHENTICATION_CERTIFICATE)
                    .with(Param::new(0, b"IPA_2222AA".to_vec()))
                    .encode(),
            }
            .encode(),
        );
        let chal_seq = chal_out
            .iter()
            .find_map(|o| match o {
                Output::Send(b) => Some(Packet::decode(b).unwrap().0.seq),
                _ => None,
            })
            .unwrap();
        let auth_out = dev.on_bytes(
            &Packet {
                control: ctrl::ACK,
                seq: 0x13,
                ack: chal_seq,
                session: 1,
                payload: Message::new(msg::AUTHENTICATION_RESPONSE)
                    .with(Param::new(0, vec![0x55; 128]))
                    .encode(),
            }
            .encode(),
        );
        let aa05_seq = auth_out
            .iter()
            .find_map(|o| match o {
                Output::Send(b) => Some(Packet::decode(b).unwrap().0.seq),
                _ => None,
            })
            .unwrap();
        assert_eq!(dev.state(), Iap2State::Ready);

        // Simulate MG3 post-auth burst: 0xAE00 (old ack) + 0xAE03 (new ack = aa05_seq), while
        // `ep_out` NAKs the first 2 writes during AirTunes startup!
        let ae00 = Packet {
            control: ctrl::ACK,
            seq: 0x14,
            ack: chal_seq,
            session: 1,
            payload: Message::new(0xae00).encode(),
        }
        .encode()
        .to_vec();
        let ae03 = Packet {
            control: ctrl::ACK,
            seq: 0x15,
            ack: aa05_seq,
            session: 1,
            payload: Message::new(0xae03)
                .with(Param::new(0, vec![0x03, 0xe8]))
                .encode(),
        }
        .encode()
        .to_vec();

        let mut io = MockCarIo {
            rx_chunks: VecDeque::from([ae00, ae03]),
            tx_frames: Vec::new(),
            nak_next_writes: 2,
        };
        let mut rx_buf = vec![0u8; 1024];

        // Pass 1: drains both 0xAE00 + 0xAE03, coalesces 9-byte ACK, hits NAK #1 without error!
        let n = io.read(&mut rx_buf, Duration::from_millis(10)).unwrap();
        let mut outs = dev.on_bytes(&rx_buf[..n]);
        let n2 = io.try_read(&mut rx_buf).unwrap();
        outs.extend(dev.on_bytes(&rx_buf[..n2]));
        flush_outputs(&mut io, &mut dev, &mut rx_buf, outs, &mut |_| {}).unwrap();
        assert!(io.tx_frames.is_empty());
        assert_eq!(dev.state(), Iap2State::Ready);

        // Pass 2 (after 230ms): hits NAK #2 without error!
        std::thread::sleep(Duration::from_millis(230));
        let outs2 = dev.tick();
        flush_outputs(&mut io, &mut dev, &mut rx_buf, outs2, &mut |_| {}).unwrap();
        assert!(io.tx_frames.is_empty());

        // Pass 3 (after another 230ms): MG3 busy window ends -> 0xAE01 delivered cleanly!
        std::thread::sleep(Duration::from_millis(230));
        let outs3 = dev.tick();
        flush_outputs(&mut io, &mut dev, &mut rx_buf, outs3, &mut |_| {}).unwrap();
        assert_eq!(io.tx_frames.len(), 1);
        let (delivered, _) = Packet::decode(&io.tx_frames[0]).unwrap();
        assert_eq!(delivered.ack, 0x15);
        assert_eq!(Message::decode(&delivered.payload).unwrap().id, 0xae01);
    }
}
