//! Atomic file write helpers (temp + fsync + replace with Windows lock retries 5/32/33).
//! Ported from `src/image_io.py`.

use crate::{CoreError, CoreResult};
use serde::Serialize;
use serde_json::ser::{PrettyFormatter, Serializer};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_REPLACE_RETRIES: usize = 5;
pub const DEFAULT_REPLACE_RETRY_DELAY: Duration = Duration::from_millis(50);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
#[cfg(windows)]
const FILE_SHARE_READ_ONLY: u32 = 0x0000_0001;

/// Returns `true` if `meta` describes a symlink or Windows NTFS reparse point (junction/mount).
#[cfg(windows)]
pub fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

/// Returns `true` if `meta` describes a symlink.
#[cfg(not(windows))]
pub fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

/// Checks every existing path component (excluding filesystem roots) for symlinks or reparse points.
pub fn ensure_no_reparse_in_path(path: &Path) -> CoreResult<()> {
    for ancestor in path.ancestors() {
        if ancestor.as_os_str().is_empty() || ancestor.parent().is_none() {
            continue;
        }
        match std::fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) {
                    return Err(CoreError::InvalidArgument(format!(
                        "Refusing symlink or NTFS reparse point at {}",
                        ancestor.display()
                    )));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(CoreError::Io(err)),
        }
    }
    Ok(())
}

/// Creates `dir` component-by-component, rejecting any pre-existing or raced symlink/reparse point.
pub fn create_dir_all_no_reparse(dir: &Path) -> CoreResult<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    ensure_no_reparse_in_path(dir)?;
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {
                cur.push(comp);
                continue;
            }
            Component::ParentDir | Component::Normal(_) => {
                cur.push(comp);
            }
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) {
                    return Err(CoreError::InvalidArgument(format!(
                        "Refusing symlink or NTFS reparse point directory {}",
                        cur.display()
                    )));
                }
                if !meta.is_dir() {
                    return Err(CoreError::Io(std::io::Error::new(
                        ErrorKind::AlreadyExists,
                        format!("non-directory component at {}", cur.display()),
                    )));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                match std::fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(create_err) if create_err.kind() == ErrorKind::AlreadyExists => {}
                    Err(create_err) => return Err(CoreError::Io(create_err)),
                }
                let meta = std::fs::symlink_metadata(&cur)?;
                if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                    return Err(CoreError::InvalidArgument(format!(
                        "Refusing symlink or non-directory created at {}",
                        cur.display()
                    )));
                }
            }
            Err(err) => return Err(CoreError::Io(err)),
        }
    }
    Ok(())
}

fn open_file_no_follow_inner(path: &Path, lock_read_only: bool) -> CoreResult<File> {
    ensure_no_reparse_in_path(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    if is_reparse_or_symlink(&meta) || !meta.is_file() {
        return Err(CoreError::InvalidArgument(format!(
            "Refusing symlink, reparse point, or non-regular file at {}",
            path.display()
        )));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        if lock_read_only {
            opts.share_mode(FILE_SHARE_READ_ONLY);
        }
    }
    #[cfg(not(windows))]
    let _ = lock_read_only;

    let file = opts.open(path)?;
    let fmeta = file.metadata()?;
    if is_reparse_or_symlink(&fmeta) || !fmeta.is_file() {
        return Err(CoreError::InvalidArgument(format!(
            "Refusing symlink/reparse file handle at {}",
            path.display()
        )));
    }
    Ok(file)
}

/// Opens an existing regular file for reading without following symlinks or NTFS reparse points.
pub fn open_file_no_follow_read(path: &Path) -> CoreResult<File> {
    open_file_no_follow_inner(path, false)
}

/// Opens an existing regular file with Windows `FILE_SHARE_READ` lock and no-reparse verification.
pub fn open_file_no_follow_locked_read(path: &Path) -> CoreResult<File> {
    open_file_no_follow_inner(path, true)
}

/// Exclusively creates a new regular file without following symlinks or reparse points.
pub fn create_file_no_follow_exclusive(path: &Path) -> CoreResult<File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_dir_all_no_reparse(parent)?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && is_reparse_or_symlink(&meta)
    {
        return Err(CoreError::InvalidArgument(format!(
            "Refusing existing symlink/reparse point at {}",
            path.display()
        )));
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts.open(path)?;
    let fmeta = file.metadata()?;
    if is_reparse_or_symlink(&fmeta) || !fmeta.is_file() {
        return Err(CoreError::InvalidArgument(format!(
            "Refusing symlink/reparse destination at {}",
            path.display()
        )));
    }
    Ok(file)
}

/// Safely copies `src` to `dst` without following symlinks/junctions and via atomic temp replace.
pub fn copy_file_no_follow(src: &Path, dst: &Path) -> CoreResult<u64> {
    let mut reader = open_file_no_follow_read(src)?;
    let mut tmp = AtomicTempFile::new(dst, "copy")?;
    let bytes = std::io::copy(&mut reader, tmp.as_file_mut()?)?;
    tmp.commit(DEFAULT_REPLACE_RETRIES, DEFAULT_REPLACE_RETRY_DELAY)?;
    Ok(bytes)
}

pub fn next_temp_nonce() -> u64 {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    // Mix monotonic counter with clock nanos and PID for non-predictable sibling temp names.
    nanos
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ u64::from(std::process::id()).rotate_left(17)
}

/// Returns `true` for transient file-lock / sharing errors worth retrying on replace.
pub fn is_retryable_replace_error(err: &std::io::Error) -> bool {
    if err.kind() == ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33)
        if matches!(err.raw_os_error(), Some(5 | 32 | 33)) {
            return true;
        }
    }
    #[cfg(unix)]
    {
        // EPERM (1), EACCES (13), EBUSY (16)
        if matches!(err.raw_os_error(), Some(1 | 13 | 16)) {
            return true;
        }
    }
    false
}

/// Replaces `dst` with `src` using `std::fs::rename`, retrying on transient lock errors.
pub fn replace_with_retry(
    src: &Path,
    dst: &Path,
    retries: usize,
    retry_delay: Duration,
) -> CoreResult<()> {
    replace_with_retry_using(src, dst, retries, retry_delay, |s, d| std::fs::rename(s, d))
}

/// Testable retry wrapper around an arbitrary `replace_fn`.
pub fn replace_with_retry_using<F>(
    src: &Path,
    dst: &Path,
    retries: usize,
    retry_delay: Duration,
    mut replace_fn: F,
) -> CoreResult<()>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let max_attempts = retries.saturating_add(1);
    for attempt in 0..max_attempts {
        match replace_fn(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) => {
                if attempt + 1 < max_attempts && is_retryable_replace_error(&err) {
                    if !retry_delay.is_zero() {
                        std::thread::sleep(retry_delay);
                    }
                    continue;
                }
                return Err(CoreError::Io(err));
            }
        }
    }
    unreachable!("loop always returns when max_attempts >= 1")
}

/// RAII sibling temporary file that automatically cleans up on drop unless committed.
pub struct AtomicTempFile {
    file: Option<File>,
    temp_path: PathBuf,
    dst: PathBuf,
    committed: bool,
}

impl AtomicTempFile {
    pub fn new(dst: &Path, prefix: &str) -> CoreResult<Self> {
        let parent = match dst.parent() {
            Some(p) if !p.as_os_str().is_empty() => {
                create_dir_all_no_reparse(p)?;
                p
            }
            _ => Path::new("."),
        };
        if let Ok(meta) = std::fs::symlink_metadata(dst)
            && is_reparse_or_symlink(&meta)
        {
            return Err(CoreError::InvalidArgument(format!(
                "Refusing symlink or reparse destination at {}",
                dst.display()
            )));
        }

        let sanitized_prefix = if prefix.trim().is_empty() {
            "tmp"
        } else {
            prefix.trim().trim_start_matches('.')
        };
        let pid = std::process::id();

        for _ in 0..1024 {
            let nonce = next_temp_nonce();
            let temp_name = format!(".{sanitized_prefix}-{pid}-{nonce:016x}.tmp");
            let temp_path = parent.join(temp_name);
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            }
            match opts.open(&temp_path) {
                Ok(file) => {
                    return Ok(Self {
                        file: Some(file),
                        temp_path,
                        dst: dst.to_path_buf(),
                        committed: false,
                    });
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(CoreError::Io(err)),
            }
        }

        Err(CoreError::Io(std::io::Error::new(
            ErrorKind::AlreadyExists,
            "failed to allocate unique temporary file",
        )))
    }

    pub fn path(&self) -> &Path {
        &self.temp_path
    }

    pub fn as_file_mut(&mut self) -> CoreResult<&mut File> {
        self.file.as_mut().ok_or_else(|| {
            CoreError::InvalidData("temporary file handle already closed".to_owned())
        })
    }

    pub fn commit(mut self, retries: usize, retry_delay: Duration) -> CoreResult<()> {
        if let Some(mut file) = self.file.take() {
            file.flush()?;
            file.sync_all()?;
            drop(file);
        }
        ensure_no_reparse_in_path(&self.dst)?;
        replace_with_retry(&self.temp_path, &self.dst, retries, retry_delay)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for AtomicTempFile {
    fn drop(&mut self) {
        if !self.committed {
            drop(self.file.take());
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

/// Atomically writes `data` to `path` using default retry settings (`5 x 50ms`).
pub fn write_bytes_atomic(path: &Path, data: &[u8]) -> CoreResult<()> {
    write_bytes_atomic_with_retry(
        path,
        data,
        DEFAULT_REPLACE_RETRIES,
        DEFAULT_REPLACE_RETRY_DELAY,
    )
}

/// Atomically writes `data` to `path` with configurable replace retry policy.
pub fn write_bytes_atomic_with_retry(
    path: &Path,
    data: &[u8],
    retries: usize,
    retry_delay: Duration,
) -> CoreResult<()> {
    let mut tmp = AtomicTempFile::new(path, "bytes")?;
    tmp.as_file_mut()?.write_all(data)?;
    tmp.commit(retries, retry_delay)
}

/// Atomically writes UTF-8 text to `path`.
pub fn write_str_atomic(path: &Path, text: &str) -> CoreResult<()> {
    let mut tmp = AtomicTempFile::new(path, "text")?;
    tmp.as_file_mut()?.write_all(text.as_bytes())?;
    tmp.commit(DEFAULT_REPLACE_RETRIES, DEFAULT_REPLACE_RETRY_DELAY)
}

/// Serializes `value` as 4-space indented UTF-8 JSON without ASCII escaping (`ensure_ascii=False`).
pub fn to_json_pretty_4<T: Serialize + ?Sized>(value: &T) -> CoreResult<String> {
    let mut buf = Vec::new();
    let formatter = PrettyFormatter::with_indent(b"    ");
    let mut ser = Serializer::with_formatter(&mut buf, formatter);
    value.serialize(&mut ser)?;
    String::from_utf8(buf).map_err(|e| CoreError::InvalidData(format!("non-UTF-8 JSON: {e}")))
}

/// Atomically writes `value` as 4-space indented UTF-8 JSON with default retry settings.
pub fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> CoreResult<()> {
    write_json_atomic_with_retry(
        path,
        value,
        DEFAULT_REPLACE_RETRIES,
        DEFAULT_REPLACE_RETRY_DELAY,
    )
}

/// Atomically writes `value` as 4-space indented UTF-8 JSON with custom retry settings.
pub fn write_json_atomic_with_retry<T: Serialize + ?Sized>(
    path: &Path,
    value: &T,
    retries: usize,
    retry_delay: Duration,
) -> CoreResult<()> {
    let json = to_json_pretty_4(value)?;
    let mut tmp = AtomicTempFile::new(path, "json")?;
    tmp.as_file_mut()?.write_all(json.as_bytes())?;
    tmp.commit(retries, retry_delay)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn make_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "gh_core_atomic_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn write_json_atomic_uses_4_space_utf8_and_cleans_temps() {
        let base = make_temp_dir("utf8");
        let target = base.join("tiếng_việt").join("thiết_lập.json");
        let payload = json!({
            "language": "vi",
            "instructions": "Ngôn ngữ tiếng Việt — phím tắt",
            "nested": {
                "enabled": true
            }
        });

        write_json_atomic(&target, &payload).expect("write_json_atomic");

        let text = std::fs::read_to_string(&target).expect("read back utf8 json");
        assert!(text.contains("\n    \"instructions\": \"Ngôn ngữ tiếng Việt — phím tắt\""));
        assert!(text.contains("\n        \"enabled\": true"));
        assert!(!text.contains("\\u"));

        let parent = target.parent().expect("parent");
        let entries: Vec<_> = std::fs::read_dir(parent)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_name(), "thiết_lập.json");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn replace_with_retry_retries_sharing_and_permission_errors() {
        #[cfg(windows)]
        let raw_codes: &[i32] = &[5, 32, 33];
        #[cfg(not(windows))]
        let raw_codes: &[i32] = &[1, 13]; // EPERM, EACCES
        for &raw_code in raw_codes {
            let mut calls = 0usize;
            replace_with_retry_using(
                Path::new("a"),
                Path::new("b"),
                5,
                Duration::ZERO,
                |_, _| {
                    calls += 1;
                    if calls < 3 {
                        Err(std::io::Error::from_raw_os_error(raw_code))
                    } else {
                        Ok(())
                    }
                },
            )
            .expect("succeeds on 3rd attempt");
            assert_eq!(calls, 3);
        }

        let mut perm_calls = 0usize;
        replace_with_retry_using(
            Path::new("a"),
            Path::new("b"),
            5,
            Duration::ZERO,
            |_, _| {
                perm_calls += 1;
                if perm_calls < 3 {
                    Err(std::io::Error::new(ErrorKind::PermissionDenied, "locked"))
                } else {
                    Ok(())
                }
            },
        )
        .expect("succeeds on PermissionDenied retry");
        assert_eq!(perm_calls, 3);

        // Exhaustion fails after retries + 1 attempts
        let mut exhaust_calls = 0usize;
        let err = replace_with_retry_using(
            Path::new("a"),
            Path::new("b"),
            5,
            Duration::ZERO,
            |_, _| {
                exhaust_calls += 1;
                Err(std::io::Error::new(ErrorKind::PermissionDenied, "still locked"))
            },
        )
        .expect_err("exhausted retries must fail");
        assert_eq!(exhaust_calls, 6);
        assert!(matches!(err, CoreError::Io(_)));

        // Non-retryable error fails on attempt 1
        let mut nf_calls = 0usize;
        let err = replace_with_retry_using(
            Path::new("a"),
            Path::new("b"),
            5,
            Duration::ZERO,
            |_, _| {
                nf_calls += 1;
                Err(std::io::Error::new(ErrorKind::NotFound, "missing"))
            },
        )
        .expect_err("NotFound must not retry");
        assert_eq!(nf_calls, 1);
        assert!(matches!(err, CoreError::Io(_)));
    }

    #[test]
    fn failed_atomic_temp_file_cleans_up_on_drop() {
        let base = make_temp_dir("drop_cleanup");
        let dst = base.join("out.bin");
        let temp_path = {
            let mut tmp = AtomicTempFile::new(&dst, "cleanup").expect("create temp");
            tmp.as_file_mut()
                .expect("file")
                .write_all(b"partial")
                .expect("write");
            let p = tmp.path().to_path_buf();
            assert!(p.is_file());
            p
            // tmp dropped without commit
        };
        assert!(!temp_path.exists());
        assert!(!dst.exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
