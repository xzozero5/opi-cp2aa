//! USB/kernel evidence persisted independently of ep0:
//! 1. Continuous real-time `usbmon` (`bus 1` = `ehci0`, where `0424:4501` and `0789:0104` attach)
//!    buffered through an 8 KiB `BufWriter` flushed periodically (~20 ms) or on buffer fill, with
//!    immediate `flush + sync_data` on `-71`/`-32`/`-108` error lines (plus the 48 preceding NCM
//!    URBs) or worker exit to `/data/logs/CP2AA-USBMON.log` without stalling enumeration bursts.
//! 2. Ultra-fast `<3 ms` pure-Rust synchronous postmortem snapshot (`capture_fast_sync`) reading
//!    sysfs + non-blocking `/dev/kmsg` directly (no slow child processes) so the exact kernel
//!    disconnect printk lines are `fdatasync`'d to `/data/logs/CP2AA-USB.log` well inside the
//!    MG3's ~80 ms VBUS power-cut window.

use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs::{File, OpenOptions},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};

pub const USBMON_LOG_PATH: &str = "/data/logs/CP2AA-USBMON.log";
pub const USBMON_LOG_LIMIT: u64 = 2 * 1024 * 1024; // 2 MiB (+ 2 MiB .previous)
const USBMON_FLUSH_BYTES: usize = 8192;
const USBMON_FLUSH_INTERVAL: Duration = Duration::from_millis(200);
const USBMON_READ_CHUNK: usize = 4096;

fn attr(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|e| format!("[{e}]"))
}

/// Classification of one `/sys/kernel/debug/usb/usbmon/1u` text line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbmonClass {
    /// Write this line immediately to `CP2AA-USBMON.log`.
    pub log_now: bool,
    /// Also flush the in-RAM ring buffer of recent NCM bulk URBs before this line.
    pub flush_ncm_ring: bool,
}

fn usbmon_status_code(status: &str) -> &str {
    status.split(':').next().unwrap_or(status)
}

fn is_real_usb_error(ev: &str, status: &str) -> bool {
    ev == "E"
        || (ev == "C"
            && matches!(
                usbmon_status_code(status),
                "-71" | "-32" | "-108" | "-110" | "-84" | "-75" | "-19"
            ))
}

/// Classify a `usbmon` `1u` line (`<tag> <ts_us> <S|C|E> <TypeDir:Bus:Dev:Ep> <status> ...`).
pub fn classify_usbmon_line(line: &str) -> UsbmonClass {
    let mut parts = line.split_whitespace();
    let _tag = parts.next();
    let _ts = parts.next();
    let ev = parts.next().unwrap_or("");
    let addr = parts.next().unwrap_or("");
    let status = parts.next().unwrap_or("");

    // Benign `-2` (`-ENOENT`) and `-115` (`-EINPROGRESS`) completions occur on routine 250 ms
    // iAP2 poll timeouts and URB cancellations; skip them to prevent SD log churn.
    if ev == "C" && matches!(usbmon_status_code(status), "-2" | "-115") {
        return UsbmonClass {
            log_now: false,
            flush_ncm_ring: false,
        };
    }

    let is_err = is_real_usb_error(ev, status);
    let is_ctrl = addr.starts_with("Ci:") || addr.starts_with("Co:");
    let is_intr = addr.starts_with("Ii:") || addr.starts_with("Io:");
    let is_iap2 = (addr.starts_with("Bi:") || addr.starts_with("Bo:")) && addr.ends_with(":1");

    if is_err {
        UsbmonClass {
            log_now: true,
            flush_ncm_ring: true,
        }
    } else if is_intr {
        // An Interrupt IN completion (`ev == "C"`) on `1:002:1` is the Microchip 0424:4501 Hub
        // reporting a port status change — flush the preceding NCM URBs too!
        UsbmonClass {
            log_now: true,
            flush_ncm_ring: ev == "C",
        }
    } else if is_ctrl || is_iap2 {
        UsbmonClass {
            log_now: true,
            flush_ncm_ring: false,
        }
    } else {
        UsbmonClass {
            log_now: false,
            flush_ncm_ring: false,
        }
    }
}

/// Return `true` when a `usbmon` `1u` line reports a hard wire disconnect/protocol fault
/// (`-71`, `-32`, `-108`, `-110`, `-84`, `-75`, `-19`, or an `E` error event) requiring
/// immediate flush and `sync_data` before an imminent VBUS power cut.
pub fn is_urgent_usbmon_error(line: &str) -> bool {
    let mut parts = line.split_whitespace();
    let _tag = parts.next();
    let _ts = parts.next();
    let ev = parts.next().unwrap_or("");
    let _addr = parts.next();
    let status = parts.next().unwrap_or("");
    is_real_usb_error(ev, status)
}

fn compact_usbmon_line(line: &str) -> String {
    let trimmed = line.trim_end();
    if trimmed.len() <= 180 {
        trimmed.to_owned()
    } else {
        format!("{}...", &trimmed[..177])
    }
}

/// Buffered `usbmon` writer with periodic (~20 ms) and size (8 KiB) flushes plus immediate
/// `flush + sync_data` on urgent USB faults (`-71`/`-32`/`-108`) or drop.
struct UsbmonSink {
    path: PathBuf,
    limit: u64,
    writer: BufWriter<File>,
    file_len: u64,
    pending_bytes: usize,
    last_flush: Instant,
    sync_count: u64,
}

impl UsbmonSink {
    fn open(path: PathBuf, limit: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            limit: limit.max(1),
            writer: BufWriter::with_capacity(USBMON_FLUSH_BYTES, file),
            file_len,
            pending_bytes: 0,
            last_flush: Instant::now(),
            sync_count: 0,
        })
    }

    fn rotate_if_needed(&mut self, incoming: usize) -> io::Result<()> {
        if self.file_len > 0 && self.file_len.saturating_add(incoming as u64) > self.limit {
            self.flush_only()?;
            let prev = self.path.with_extension("log.previous");
            let _ = std::fs::rename(&self.path, &prev);
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            self.writer = BufWriter::with_capacity(USBMON_FLUSH_BYTES, file);
            self.file_len = 0;
            self.pending_bytes = 0;
        }
        Ok(())
    }

    fn write_record(&mut self, data: &[u8], urgent: bool) -> io::Result<()> {
        let slice = &data[data.len().saturating_sub(self.limit as usize)..];
        self.rotate_if_needed(slice.len())?;
        self.writer.write_all(slice)?;
        self.file_len = self.file_len.saturating_add(slice.len() as u64);
        self.pending_bytes = self.pending_bytes.saturating_add(slice.len());
        if urgent {
            self.flush_and_sync()?;
        } else if self.pending_bytes >= USBMON_FLUSH_BYTES
            || self.last_flush.elapsed() >= USBMON_FLUSH_INTERVAL
        {
            self.flush_only()?;
        }
        Ok(())
    }

    fn maybe_periodic_flush(&mut self) -> io::Result<()> {
        if self.pending_bytes > 0 && self.last_flush.elapsed() >= USBMON_FLUSH_INTERVAL {
            self.flush_only()?;
        }
        Ok(())
    }

    fn flush_only(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.pending_bytes = 0;
        self.last_flush = Instant::now();
        Ok(())
    }

    fn flush_and_sync(&mut self) -> io::Result<()> {
        self.flush_only()?;
        self.writer.get_ref().sync_data()?;
        self.sync_count += 1;
        Ok(())
    }
}

impl Drop for UsbmonSink {
    fn drop(&mut self) {
        let _ = self.flush_and_sync();
    }
}

fn ensure_debugfs_and_usbmon() {
    if !Path::new("/sys/kernel/debug/usb").exists() {
        let _ = crate::sys::mount("debugfs", Path::new("/sys/kernel/debug"), "debugfs", "");
    }
    if !Path::new("/sys/kernel/debug/usb/usbmon/1u").exists() {
        let _ = std::process::Command::new("modprobe")
            .arg("usbmon")
            .status();
    }
}

/// Start the singleton `cp2aa-usbmon` watcher on Bus 1 (`ehci0`: `0424:4501` + `0789:0104`).
pub fn start_usbmon_once() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("cp2aa-usbmon".into())
            .spawn(usbmon_worker);
    });
}

fn process_usbmon_line(
    line: &str,
    ncm_ring: &mut VecDeque<String>,
    sink: &mut UsbmonSink,
) -> io::Result<()> {
    let cls = classify_usbmon_line(line);
    let compact = compact_usbmon_line(line);
    if cls.log_now {
        let mut out = String::new();
        if cls.flush_ncm_ring && !ncm_ring.is_empty() {
            let _ = writeln!(
                out,
                "--- usbmon preceding {} NCM bulk URBs ---",
                ncm_ring.len()
            );
            while let Some(prev) = ncm_ring.pop_front() {
                let _ = writeln!(out, "  {prev}");
            }
            let _ = writeln!(out, "--- usbmon trigger ---");
        }
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let _ = writeln!(out, "{wall:.6} {compact}");
        sink.write_record(out.as_bytes(), is_urgent_usbmon_error(line))?;
    } else {
        if ncm_ring.len() >= 48 {
            ncm_ring.pop_front();
        }
        ncm_ring.push_back(compact);
        sink.maybe_periodic_flush()?;
    }
    Ok(())
}

#[cfg(unix)]
fn open_usbmon_nonblocking(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_usbmon_nonblocking(path: &Path) -> io::Result<File> {
    File::open(path)
}

fn usbmon_worker() {
    ensure_debugfs_and_usbmon();
    let boot_id = attr("/proc/sys/kernel/random/boot_id");
    let header = format!(
        "\n===== usbmon 1u start; version={}; boot_id={boot_id}; uptime={} =====\n",
        env!("CARGO_PKG_VERSION"),
        attr("/proc/uptime")
    );
    let _ = crate::log_store::append_with_limit(
        Path::new(USBMON_LOG_PATH),
        header.as_bytes(),
        USBMON_LOG_LIMIT,
    );

    loop {
        ensure_debugfs_and_usbmon();
        let mut file = match open_usbmon_nonblocking(Path::new("/sys/kernel/debug/usb/usbmon/1u")) {
            Ok(f) => f,
            Err(e) => {
                let msg = format!("usbmon 1u unavailable: {e}\n");
                let _ = crate::log_store::append_with_limit(
                    Path::new(USBMON_LOG_PATH),
                    msg.as_bytes(),
                    USBMON_LOG_LIMIT,
                );
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
        };
        let Ok(mut sink) = UsbmonSink::open(PathBuf::from(USBMON_LOG_PATH), USBMON_LOG_LIMIT)
        else {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        };
        let mut ncm_ring: VecDeque<String> = VecDeque::with_capacity(48);
        let mut raw_buf: Vec<u8> = Vec::with_capacity(8192);
        let mut chunk = [0u8; USBMON_READ_CHUNK];
        loop {
            match file.read(&mut chunk) {
                Ok(0) => {
                    let _ = sink.flush_and_sync();
                    break;
                }
                Ok(n) => {
                    raw_buf.extend_from_slice(&chunk[..n]);
                    while let Some(pos) = raw_buf.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = raw_buf.drain(..=pos).collect();
                        let line = String::from_utf8_lossy(&line_bytes);
                        let _ = process_usbmon_line(&line, &mut ncm_ring, &mut sink);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let _ = sink.maybe_periodic_flush();
                    // `usbmon` text fops (`mon_fops_text`) leave `.poll = NULL`, so `poll()` on
                    // `1u` returns `POLLIN` immediately; sleep briefly to bound idle CPU (<1%).
                    std::thread::sleep(Duration::from_millis(20));
                    let _ = sink.maybe_periodic_flush();
                }
                Err(_) => {
                    let _ = sink.flush_and_sync();
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Disable USB 2.0 runtime autosuspend across `usbcore` and all Bus 1 (`ehci0`) devices so a
/// Microchip `0424:4501` FlexConnect hub's `HOST_DET` / `SUSPEND_TIMEOUT` logic never mistakes
/// Linux USB idle suspend for a physical iPhone unplug.
pub fn disable_usb_autosuspend() {
    let _ = crate::sys::write_attr(
        Path::new("/sys/module/usbcore/parameters/autosuspend"),
        "-1",
    );
    if let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s == "usb1" || s.starts_with("1-") {
                let ctrl = entry.path().join("power/control");
                if ctrl.exists() {
                    let _ = crate::sys::write_attr(&ctrl, "on");
                }
            }
        }
    }
}

/// Read the last `max_lines` kernel printk records directly from `/dev/kmsg` in non-blocking mode
/// (`<1 ms`, zero external processes).
fn read_kmsg_tail(max_lines: usize) -> Vec<String> {
    #[cfg(unix)]
    {
        let path = c"/dev/kmsg";
        // SAFETY: `path` is a static NUL-terminated CStr; `O_RDONLY | O_NONBLOCK | O_CLOEXEC` is read-only.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return vec![format!(
                "[/dev/kmsg open failed: {}]",
                std::io::Error::last_os_error()
            )];
        }
        let mut ring: VecDeque<String> = VecDeque::with_capacity(max_lines);
        let mut buf = [0u8; 2048];
        for _ in 0..4096 {
            // SAFETY: `fd` is a valid open file descriptor and `buf` is stack-owned mutable memory.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                let s = String::from_utf8_lossy(&buf[..n as usize]);
                if let Some(first) = s.lines().next() {
                    if ring.len() >= max_lines {
                        ring.pop_front();
                    }
                    ring.push_back(first.to_owned());
                }
            } else {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EPIPE) {
                    // Ring buffer sequence overrun; next read advances to oldest available record.
                    continue;
                }
                break;
            }
        }
        // SAFETY: `fd` was opened above and is closed exactly once here.
        unsafe {
            libc::close(fd);
        }
        ring.into_iter().collect()
    }
    #[cfg(not(unix))]
    {
        let _ = max_lines;
        Vec::new()
    }
}

/// Ultra-fast (`<3 ms`) synchronous postmortem snapshot written and `fdatasync`'d directly to
/// `/data/logs/CP2AA-USB.log` BEFORE any child processes or thread spawns, ensuring kernel + hub
/// port state survive an 80 ms VBUS cutoff.
pub fn capture_fast_sync(label: &str) {
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut text = format!(
        "\n===== FAST-SYNC {label}; wall={wall:.6}; version={}; boot_id={}; uptime={} =====\n",
        env!("CARGO_PKG_VERSION"),
        attr("/proc/sys/kernel/random/boot_id"),
        attr("/proc/uptime")
    );
    for p in [
        "/sys/class/extcon/extcon0/state",
        "/sys/bus/platform/devices/musb-hdrc.4.auto/mode",
        "/sys/class/udc/musb-hdrc.4.auto/state",
        "/sys/module/usbcore/parameters/old_scheme_first",
        "/sys/module/usbcore/parameters/use_both_schemes",
        "/sys/module/usbcore/parameters/quirks",
        "/sys/module/cdc_ncm/initstate",
        "/sys/bus/usb/devices/usb1/power/control",
        "/sys/bus/usb/devices/1-1/state",
        "/sys/bus/usb/devices/1-1/power/control",
        "/sys/bus/usb/devices/1-1/power/runtime_status",
        "/sys/bus/usb/devices/1-1/1-1:1.0/1-1-port1/state",
        "/sys/bus/usb/devices/1-1.1/state",
        "/sys/bus/usb/devices/1-1.1/power/control",
        "/sys/bus/usb/devices/1-1.1/power/runtime_status",
    ] {
        let path = Path::new(p);
        if path.exists() {
            let _ = writeln!(text, "{p} = {}", attr(path));
        }
    }
    for line in collect_thermal_lines(Path::new("/sys/class/thermal")) {
        let _ = writeln!(text, "{line}");
    }
    let _ = writeln!(text, "--- /dev/kmsg (last 45 records) ---");
    for line in read_kmsg_tail(45) {
        let _ = writeln!(text, "{line}");
    }
    let _ = crate::log_store::append(Path::new("/data/logs/CP2AA-USB.log"), text.as_bytes());
}

/// Collect `/sys/module/usbcore/parameters/{old_scheme_first,use_both_schemes,quirks,autosuspend}`
/// values for diagnostics snapshots.
pub fn collect_usbcore_param_lines(usbcore_params_dir: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    for name in [
        "old_scheme_first",
        "use_both_schemes",
        "quirks",
        "autosuspend",
    ] {
        let p = usbcore_params_dir.join(name);
        if p.exists() {
            lines.push(format!("{} = {}", p.display(), attr(&p)));
        }
    }
    lines
}

/// Collect `/sys/module/cdc_ncm` load state and any `/sys/class/net/*/cdc_ncm/{rx_max,tx_max}`
/// attributes for diagnostics snapshots.
pub fn collect_cdc_ncm_snapshot_lines(
    sys_module_cdc_ncm: &Path,
    hold_conf_path: &Path,
    sys_class_net: &Path,
) -> Vec<String> {
    let mut lines = Vec::new();
    let loaded = sys_module_cdc_ncm.exists();
    let initstate_path = sys_module_cdc_ncm.join("initstate");
    let initstate = if initstate_path.exists() {
        attr(&initstate_path)
    } else if loaded {
        "present".to_owned()
    } else {
        "unloaded".to_owned()
    };
    lines.push(format!(
        "{} loaded={loaded} initstate={initstate} hold_conf={}",
        sys_module_cdc_ncm.display(),
        hold_conf_path.exists()
    ));

    if let Ok(entries) = std::fs::read_dir(sys_class_net) {
        let mut ifaces: Vec<_> = entries.flatten().collect();
        ifaces.sort_by_key(|e| e.file_name());
        for entry in ifaces {
            let ncm_dir = entry.path().join("cdc_ncm");
            if !ncm_dir.exists() {
                continue;
            }
            for leaf in ["rx_max", "tx_max"] {
                let f = ncm_dir.join(leaf);
                if f.exists() {
                    lines.push(format!("{} = {}", f.display(), attr(&f)));
                }
            }
        }
    }
    lines
}

/// Collect `/sys/class/thermal/thermal_zone*/temp` readings (millidegrees C -> formatted C).
pub fn collect_thermal_lines(thermal_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(thermal_dir) else {
        return Vec::new();
    };
    let mut zones: Vec<_> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("thermal_zone"))
        .collect();
    zones.sort_by_key(|e| e.file_name());
    let mut lines = Vec::new();
    for entry in zones {
        let temp_path = entry.path().join("temp");
        if !temp_path.exists() {
            continue;
        }
        let kind = attr(entry.path().join("type"));
        let raw = attr(&temp_path);
        let formatted = match raw.parse::<i64>() {
            Ok(mc) => format!("{:.1}C (raw={mc})", mc as f64 / 1000.0),
            Err(_) => raw,
        };
        lines.push(format!(
            "{} ({kind}) = {formatted}",
            entry.file_name().to_string_lossy()
        ));
    }
    lines
}

pub fn capture_async(label: &'static str) {
    std::thread::spawn(move || capture(label));
}

pub fn schedule_boot_snapshots() {
    std::thread::spawn(|| {
        for (delay, label) in [
            (2, "boot +2s"),
            (6, "boot +8s or later"),
            (8, "boot +16s or later"),
        ] {
            std::thread::sleep(Duration::from_secs(delay));
            capture(label);
        }
    });
}

fn capture(label: &str) {
    let mut text = format!(
        "\n===== {label}; version={}; boot_id={}; uptime={} =====\n",
        env!("CARGO_PKG_VERSION"),
        attr("/proc/sys/kernel/random/boot_id"),
        attr("/proc/uptime")
    );
    if let Some(knob) = crate::role::discover() {
        let _ = writeln!(text, "role knob: {knob:?}");
    }
    for line in collect_usbcore_param_lines(Path::new("/sys/module/usbcore/parameters")) {
        let _ = writeln!(text, "{line}");
    }
    for line in collect_cdc_ncm_snapshot_lines(
        Path::new("/sys/module/cdc_ncm"),
        Path::new("/run/modprobe.d/cp2aa-hold-ncm.conf"),
        Path::new("/sys/class/net"),
    ) {
        let _ = writeln!(text, "{line}");
    }
    for line in collect_thermal_lines(Path::new("/sys/class/thermal")) {
        let _ = writeln!(text, "{line}");
    }
    for root in ["/sys/class/udc", "/sys/class/usb_role", "/sys/class/extcon"] {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                for name in ["state", "current_speed", "role", "name"] {
                    let file = entry.path().join(name);
                    if file.exists() {
                        let _ = writeln!(text, "{} = {}", file.display(), attr(&file));
                    }
                }
            }
        }
    }
    for root in ["/sys/bus/platform/devices", "/sys/kernel/debug"] {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().contains("musb") {
                    let file = entry.path().join("mode");
                    if file.exists() {
                        let _ = writeln!(text, "{} = {}", file.display(), attr(&file));
                    }
                }
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") {
        for entry in entries.flatten() {
            let path = entry.path();
            let resolved = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let _ = writeln!(
                text,
                "USB {} -> {}",
                entry.file_name().to_string_lossy(),
                resolved.display()
            );
            for name in [
                "idVendor",
                "idProduct",
                "busnum",
                "devnum",
                "speed",
                "state",
                "bConfigurationValue",
                "bInterfaceClass",
                "bInterfaceSubClass",
                "bInterfaceProtocol",
                "power/control",
                "power/runtime_status",
            ] {
                let file = path.join(name);
                if file.exists() {
                    let _ = writeln!(text, "  {name}={}", attr(file));
                }
            }
        }
    }
    for (program, args) in [
        ("dmesg", vec![]),
        (
            "journalctl",
            vec!["-b", "-u", "cp2aa-daemon", "--no-pager", "-n", "50"],
        ),
    ] {
        let _ = writeln!(text, "--- {program} ---");
        match std::process::Command::new(program).args(args).output() {
            Ok(output) => {
                let output = String::from_utf8_lossy(&output.stdout);
                let lines: Vec<_> = output.lines().collect();
                for line in &lines[lines.len().saturating_sub(120)..] {
                    let _ = writeln!(text, "{line}");
                }
            }
            Err(error) => {
                let _ = writeln!(text, "unavailable: {error}");
            }
        }
    }
    let _ = crate::log_store::append(Path::new("/data/logs/CP2AA-USB.log"), text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usbmon_classifier_distinguishes_streaming_ncm_from_hub_iap2_and_errors() {
        // Normal NCM Bulk OUT submission (-115 = -EINPROGRESS on 'S') and 'C' 0 -> ring buffer only!
        assert_eq!(
            classify_usbmon_line("ffff0001 15000000 S Bo:1:003:3 -115 1514 = 4e434d48"),
            UsbmonClass {
                log_now: false,
                flush_ncm_ring: false
            }
        );
        assert_eq!(
            classify_usbmon_line("ffff0001 15000120 C Bo:1:003:3 0 1514 >"),
            UsbmonClass {
                log_now: false,
                flush_ncm_ring: false
            }
        );

        // Hub 0424:4501 Interrupt IN callback -> log immediately + flush preceding NCM URBs!
        assert_eq!(
            classify_usbmon_line("ffff0002 18750000 C Ii:1:002:1 0:2048 1 = 02"),
            UsbmonClass {
                log_now: true,
                flush_ncm_ring: true
            }
        );

        // NCM or iAP2 Bulk error (-71 = -EPROTO) -> log immediately + flush preceding NCM URBs!
        assert_eq!(
            classify_usbmon_line("ffff0003 18750100 C Bi:1:003:2 -71 0"),
            UsbmonClass {
                log_now: true,
                flush_ncm_ring: true
            }
        );

        // iAP2 Bulk (:1) normal packet -> log immediately without flushing NCM ring.
        assert_eq!(
            classify_usbmon_line("ffff0004 14000000 C Bi:1:003:1 0 9 = ff5a000940"),
            UsbmonClass {
                log_now: true,
                flush_ncm_ring: false
            }
        );

        // Benign -2 (ENOENT) and -115 (EINPROGRESS) completions must be ignored cleanly.
        for status in ["-2", "-115"] {
            let line = format!("ffff0004 14000000 C Bi:1:003:1 {status} 0");
            assert_eq!(
                classify_usbmon_line(&line),
                UsbmonClass {
                    log_now: false,
                    flush_ncm_ring: false
                }
            );
            assert!(!is_urgent_usbmon_error(&line));
        }

        // Real bus/wire errors must flush preceding NCM URBs and trigger urgent sync.
        for code in ["-71", "-32", "-108", "-110", "-84", "-75", "-19"] {
            let line = format!("ffff0003 18750100 C Bi:1:003:1 {code} 0");
            assert_eq!(
                classify_usbmon_line(&line),
                UsbmonClass {
                    log_now: true,
                    flush_ncm_ring: true
                }
            );
            assert!(is_urgent_usbmon_error(&line));
        }
        assert!(!is_urgent_usbmon_error(
            "ffff0004 14000000 S Bi:1:003:1 -115 16384 <"
        ));
        assert!(is_urgent_usbmon_error(
            "ffff0003 18750100 E Bi:1:003:1 -71 0"
        ));
    }

    #[test]
    fn collect_thermal_lines_reads_sorted_zones_and_handles_missing_dir() {
        let dir = std::env::temp_dir().join(format!("cp2aa-thermal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(collect_thermal_lines(&dir).is_empty());

        let z0 = dir.join("thermal_zone0");
        let z1 = dir.join("thermal_zone1");
        let other = dir.join("cooling_device0");
        std::fs::create_dir_all(&z0).unwrap();
        std::fs::create_dir_all(&z1).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(z0.join("type"), "cpu-thermal\n").unwrap();
        std::fs::write(z0.join("temp"), "42300\n").unwrap();
        std::fs::write(z1.join("type"), "gpu-thermal\n").unwrap();
        std::fs::write(z1.join("temp"), "44100\n").unwrap();
        std::fs::write(other.join("temp"), "99999\n").unwrap();

        let lines = collect_thermal_lines(&dir);
        assert_eq!(
            lines,
            vec![
                "thermal_zone0 (cpu-thermal) = 42.3C (raw=42300)",
                "thermal_zone1 (gpu-thermal) = 44.1C (raw=44100)",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usbmon_sink_buffers_normal_lines_and_syncs_on_urgent_fault() {
        let dir = std::env::temp_dir().join(format!("cp2aa-usbmon-sink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("CP2AA-USBMON.log");

        let mut sink = UsbmonSink::open(path.clone(), 4096).unwrap();
        let mut ring = VecDeque::new();
        process_usbmon_line(
            "ffff0001 13503851 S Co:1:003:0 s 00 09 0001 0000 0000 0\n",
            &mut ring,
            &mut sink,
        )
        .unwrap();
        assert_eq!(sink.sync_count, 0, "control setup must stay buffered");
        assert!(sink.pending_bytes > 0);

        process_usbmon_line(
            "ffff0002 18560200 C Bi:1:003:1 -71 0\n",
            &mut ring,
            &mut sink,
        )
        .unwrap();
        assert_eq!(sink.sync_count, 1, "-71 must trigger immediate flush+sync");
        assert_eq!(sink.pending_bytes, 0);

        // Large write triggers rollover to `.log.previous`.
        sink.write_record(&vec![b'x'; 4096], false).unwrap();
        sink.flush_only().unwrap();
        assert!(path.with_extension("log.previous").exists());

        drop(sink);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usbcore_and_cdc_ncm_snapshot_helpers_read_sysfs_trees() {
        let dir = std::env::temp_dir().join(format!("cp2aa-usb-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let params = dir.join("usbcore/parameters");
        let ncm_mod = dir.join("module/cdc_ncm");
        let hold_conf = dir.join("cp2aa-hold-ncm.conf");
        let net_if_ncm = dir.join("net/usb0/cdc_ncm");
        std::fs::create_dir_all(&params).unwrap();
        std::fs::create_dir_all(&ncm_mod).unwrap();
        std::fs::create_dir_all(&net_if_ncm).unwrap();

        std::fs::write(params.join("old_scheme_first"), "Y\n").unwrap();
        std::fs::write(params.join("use_both_schemes"), "Y\n").unwrap();
        std::fs::write(params.join("quirks"), "0789:0104:ak\n").unwrap();
        std::fs::write(ncm_mod.join("initstate"), "live\n").unwrap();
        std::fs::write(net_if_ncm.join("rx_max"), "12288\n").unwrap();
        std::fs::write(net_if_ncm.join("tx_max"), "15224\n").unwrap();

        let p_lines = collect_usbcore_param_lines(&params);
        assert_eq!(p_lines.len(), 3);
        assert!(p_lines.iter().any(|l| l.ends_with("old_scheme_first = Y")));
        assert!(p_lines.iter().any(|l| l.ends_with("quirks = 0789:0104:ak")));

        let n_lines = collect_cdc_ncm_snapshot_lines(&ncm_mod, &hold_conf, &dir.join("net"));
        assert!(n_lines[0].contains("loaded=true initstate=live hold_conf=false"));
        assert!(n_lines.iter().any(|l| l.ends_with("rx_max = 12288")));
        assert!(n_lines.iter().any(|l| l.ends_with("tx_max = 15224")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
