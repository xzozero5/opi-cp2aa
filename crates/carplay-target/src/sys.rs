//! Thin libc wrappers + sysfs/configfs helpers.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub fn mount(source: &str, target: &Path, fstype: &str, data: &str) -> io::Result<()> {
    let src = CString::new(source)?;
    let tgt = CString::new(target.as_os_str().as_bytes())?;
    let fst = CString::new(fstype)?;
    let dat = CString::new(data)?;
    // SAFETY: all args are valid NUL-terminated C strings live for the call.
    let r = unsafe {
        libc::mount(
            src.as_ptr(),
            tgt.as_ptr(),
            fst.as_ptr(),
            0,
            dat.as_ptr() as *const libc::c_void,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn umount(target: &Path) -> io::Result<()> {
    let tgt = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: valid C string.
    let r = unsafe { libc::umount2(tgt.as_ptr(), libc::MNT_DETACH) };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Write a sysfs/configfs attribute, annotating the path on error.
pub fn write_attr(path: &Path, value: &str) -> io::Result<()> {
    std::fs::write(path, value)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

pub fn read_attr(path: &Path) -> io::Result<String> {
    Ok(std::fs::read_to_string(path)?.trim().to_string())
}

/// 32 random bytes from the kernel RNG (iAP2 auth challenge, ephemeral session ids).
pub fn random32() -> [u8; 32] {
    let mut b = [0u8; 32];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    b
}

/// Locate the first USB device controller under /sys/class/udc (e.g. "5100000.usb").
pub fn first_udc() -> io::Result<String> {
    let mut names: Vec<String> = std::fs::read_dir("/sys/class/udc")?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
        .into_iter()
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no UDC found"))
}
