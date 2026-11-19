//! Bounded persistent diagnostic files on the journaled data partition.
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::Mutex,
};

pub const LIMIT: u64 = 2 * 1024 * 1024;
static LOCK: Mutex<()> = Mutex::new(());

pub fn append(path: &Path, data: &[u8]) -> io::Result<()> {
    append_bounded(path, data, LIMIT, true)
}

pub fn append_with_limit(path: &Path, data: &[u8], limit: u64) -> io::Result<()> {
    append_bounded(path, data, limit, true)
}

/// Append bounded diagnostic data without per-write `sync_data()`, syncing the parent directory
/// only when the file is newly created or rotated to `.log.previous`.
pub fn append_nosync(path: &Path, data: &[u8]) -> io::Result<()> {
    append_bounded(path, data, LIMIT, false)
}

fn append_bounded(path: &Path, data: &[u8], limit: u64, sync_file: bool) -> io::Result<()> {
    let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("log has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let data = &data[data.len().saturating_sub(limit as usize)..];
    let meta = std::fs::metadata(path).ok();
    let existed = meta.is_some();
    let size = meta.map(|m| m.len()).unwrap_or(0);
    let mut rotated = false;
    if size > 0 && size.saturating_add(data.len() as u64) > limit {
        std::fs::rename(path, path.with_extension("log.previous"))?;
        rotated = true;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(data)?;
    if sync_file {
        file.sync_data()?;
    }
    #[cfg(unix)]
    if !existed || rotated {
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = (existed, rotated);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rollover_retains_previous_records_and_bounds_current_file() {
        let dir = std::env::temp_dir().join(format!("cp2aa-log-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("test.log");
        append_bounded(&path, b"first\n", 12, true).unwrap();
        append_bounded(&path, b"second\n", 12, true).unwrap();
        assert_eq!(
            std::fs::read(path.with_extension("log.previous")).unwrap(),
            b"first\n"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"second\n");
        append_bounded(&path, b"a single record larger than the limit\n", 12, true).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 12);
        assert!(
            std::fs::metadata(path.with_extension("log.previous"))
                .unwrap()
                .len()
                <= 12
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn limit_is_2_mib_and_nosync_rolls_over_cleanly() {
        assert_eq!(LIMIT, 2 * 1024 * 1024);
        let dir =
            std::env::temp_dir().join(format!("cp2aa-log-store-nosync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("deferred.log");
        append_bounded(&path, b"alpha\n", 10, false).unwrap();
        append_bounded(&path, b"beta\n", 10, false).unwrap();
        assert_eq!(
            std::fs::read(path.with_extension("log.previous")).unwrap(),
            b"alpha\n"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"beta\n");
        append_nosync(&path, b"gamma\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"beta\ngamma\n");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
