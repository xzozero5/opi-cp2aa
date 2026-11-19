//! OTA binary handling: validate an uploaded daemon is an aarch64 Linux ELF before it can replace
//! the running one. The actual atomic install + restart is done by `/usr/local/sbin/cp2aa-ota-install`
//! (so it works even with a read-only rootfs); here we only gatekeep and shell out.

use std::path::Path;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OtaError {
    #[error("not an ELF file")]
    NotElf,
    #[error("not a 64-bit ELF")]
    Not64Bit,
    #[error("not little-endian")]
    NotLe,
    #[error("wrong architecture (e_machine={0:#x}, want 0xB7 aarch64)")]
    WrongArch(u16),
    #[error("truncated header")]
    Truncated,
}

pub const EM_AARCH64: u16 = 0xB7;

/// Validate an in-memory ELF header. Checks magic, 64-bit, little-endian, e_machine == aarch64.
pub fn validate_aarch64_elf(bytes: &[u8]) -> Result<(), OtaError> {
    if bytes.len() < 20 {
        return Err(OtaError::Truncated);
    }
    if &bytes[0..4] != b"\x7fELF" {
        return Err(OtaError::NotElf);
    }
    if bytes[4] != 2 {
        return Err(OtaError::Not64Bit);
    }
    if bytes[5] != 1 {
        return Err(OtaError::NotLe);
    }
    let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    if e_machine != EM_AARCH64 {
        return Err(OtaError::WrongArch(e_machine));
    }
    Ok(())
}

/// Install `bytes` as the new daemon via the setuid-safe helper script. Returns the helper's stdout.
pub fn install(bytes: &[u8], staging_dir: &Path, installer: &Path) -> std::io::Result<String> {
    validate_aarch64_elf(bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    std::fs::create_dir_all(staging_dir)?;
    let staged = staging_dir.join("cp2aa-daemon.upload");
    std::fs::write(&staged, bytes)?;
    let out = std::process::Command::new(installer)
        .arg(&staged)
        .output()?;
    let _ = std::fs::remove_file(&staged);
    if !out.status.success() {
        return Err(std::io::Error::other(
            String::from_utf8_lossy(&out.stderr).to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elf_header(class: u8, data: u8, machine: u16) -> Vec<u8> {
        let mut v = vec![0u8; 20];
        v[0..4].copy_from_slice(b"\x7fELF");
        v[4] = class;
        v[5] = data;
        v[18..20].copy_from_slice(&machine.to_le_bytes());
        v
    }

    #[test]
    fn accepts_aarch64_le_64bit() {
        assert_eq!(validate_aarch64_elf(&elf_header(2, 1, EM_AARCH64)), Ok(()));
    }

    #[test]
    fn rejects_wrong_everything() {
        assert_eq!(
            validate_aarch64_elf(&[
                b'M', b'Z', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
            ]),
            Err(OtaError::NotElf)
        );
        assert_eq!(
            validate_aarch64_elf(&elf_header(1, 1, EM_AARCH64)),
            Err(OtaError::Not64Bit)
        );
        assert_eq!(
            validate_aarch64_elf(&elf_header(2, 2, EM_AARCH64)),
            Err(OtaError::NotLe)
        );
        assert_eq!(
            validate_aarch64_elf(&elf_header(2, 1, 0x3E)),
            Err(OtaError::WrongArch(0x3E))
        ); // x86-64
        assert_eq!(
            validate_aarch64_elf(&[0x7f, b'E']),
            Err(OtaError::Truncated)
        );
    }
}
