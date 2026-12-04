use crate::error::{Error, ErrorKind, Result};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Cooperative cancellation token shared across provisioning, tunnels, and plugin runs.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::new(ErrorKind::Cancelled, "operation cancelled"))
        } else {
            Ok(())
        }
    }
}

/// Current Unix epoch timestamp in seconds.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn now_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn system_time_from_secs(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

pub fn system_time_to_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// POSIX single-quote escaping for safe shell argv assembly (e.g. OpenSSH ProxyCommand).
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@%_+=:,./-".contains(&b))
    {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\"'\"'");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Strict environment variable name validation (`[A-Za-z_][A-Za-z0-9_]*`).
pub fn is_env_key(k: &str) -> bool {
    let mut chars = k.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Return at most the last `max_bytes` UTF-8 safe tail of a string.
pub fn tail(s: &str, max_bytes: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    let mut idx = trimmed.len().saturating_sub(max_bytes);
    while idx < trimmed.len() && !trimmed.is_char_boundary(idx) {
        idx += 1;
    }
    format!("…{}", &trimmed[idx..])
}

mod redact;
pub use redact::{redact_json, redact_secrets};
pub(crate) use redact::{value_contains_literal, DiagnosticRedactor};

/// Standard RFC 4648 Base64 encoder (zero dependencies).
pub fn b64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
        let b2 = if i + 2 < bytes.len() { bytes[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < bytes.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < bytes.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

/// FNV-1a 64-bit hash for fast snapshot delta deduplication.
pub fn fnv1a_64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in data {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub const MAX_STATE_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_CREDENTIAL_BYTES: u64 = 256 * 1024;

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid takes no pointers and always succeeds on POSIX.
    unsafe { geteuid() }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) modified: SystemTime,
    pub(crate) len: u64,
    #[cfg(unix)]
    pub(crate) identity: (u64, u64, i64, i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskStamp {
    Missing,
    Regular(FileStamp),
    Irregular,
}

impl DiskStamp {
    pub(crate) fn of_path(path: &Path) -> Self {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => {
                FileStamp::from_meta(&meta).map_or(Self::Irregular, Self::Regular)
            }
            Ok(_) => Self::Irregular,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::Missing,
            Err(_) => Self::Irregular,
        }
    }
}

impl FileStamp {
    pub(crate) fn from_meta(meta: &Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            modified: meta.modified()?,
            len: meta.len(),
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

fn is_temp_root(path: &Path) -> bool {
    let tmp = std::env::temp_dir();
    if path == tmp {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        static TMP_ID: OnceLock<Option<(u64, u64)>> = OnceLock::new();
        let tmp_id = *TMP_ID.get_or_init(|| fs::metadata(&tmp).ok().map(|m| (m.dev(), m.ino())));
        if let (Some(want), Ok(meta)) = (tmp_id, fs::symlink_metadata(path)) {
            return (meta.dev(), meta.ino()) == want;
        }
        false
    }
    #[cfg(not(unix))]
    {
        static TMP_CANON: OnceLock<Option<PathBuf>> = OnceLock::new();
        let canon = TMP_CANON.get_or_init(|| tmp.canonicalize().ok());
        canon.is_some() && path.canonicalize().ok().as_ref() == canon.as_ref()
    }
}

fn harden_existing_dir(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() {
        return Err(Error::invalid(
            "path",
            format!("{} must be a real directory, not a symlink", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        if meta.uid() != current_euid() {
            return Err(Error::invalid(
                "path",
                format!("{} is not owned by the current user", path.display()),
            ));
        }
        if meta.permissions().mode() & 0o777 != 0o700 {
            let mut opts = OpenOptions::new();
            opts.read(true);
            #[cfg(target_os = "linux")]
            opts.custom_flags(0o400000 | 0o200000); // O_NOFOLLOW | O_DIRECTORY
            #[cfg(target_os = "macos")]
            opts.custom_flags(0x0100 | 0x100000); // O_NOFOLLOW | O_DIRECTORY
            if let Ok(dir) = opts.open(path) {
                let fd_meta = dir.metadata()?;
                if !fd_meta.is_dir() || fd_meta.uid() != current_euid() {
                    return Err(Error::invalid(
                        "path",
                        format!("{} must be an owner-owned directory", path.display()),
                    ));
                }
                dir.set_permissions(fs::Permissions::from_mode(0o700))?;
            } else {
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
        }
    }
    Ok(())
}

/// Ensure `path` is a real directory owned by the current user with `0700` permissions on Unix.
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => return harden_existing_dir(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    harden_existing_dir(path)
}

/// Ensure `root` and each nested child directory exist with `0700` permissions on Unix.
pub fn ensure_private_subdir(root: &Path, parts: &[&str]) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    ensure_private_dir(&cur)?;
    for part in parts {
        cur.push(part);
        ensure_private_dir(&cur)?;
    }
    Ok(cur)
}

/// Open a regular file without following symlinks or blocking on FIFOs.
pub fn open_private_nofollow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "linux")]
        const FLAGS: i32 = 0o400000 | 0o4000; // O_NOFOLLOW | O_NONBLOCK
        #[cfg(target_os = "macos")]
        const FLAGS: i32 = 0x0100 | 0x0004; // O_NOFOLLOW | O_NONBLOCK
        options.custom_flags(FLAGS);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "symlinks are rejected",
        ));
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Read a regular file (without following symlinks) up to `max_bytes`, returning its fd-atomic `DiskStamp`.
pub(crate) fn read_private_bounded_stamped(
    path: &Path,
    max_bytes: u64,
) -> io::Result<(Vec<u8>, DiskStamp)> {
    let file = open_private_nofollow(path)?;
    let meta = file.metadata()?;
    let stamp = FileStamp::from_meta(&meta).map_or(DiskStamp::Irregular, DiskStamp::Regular);
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} bytes"),
        ));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    file.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} bytes"),
        ));
    }
    Ok((buf, stamp))
}

/// Read a regular file (without following symlinks) up to `max_bytes`.
pub fn read_private_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    read_private_bounded_stamped(path, max_bytes).map(|(buf, _)| buf)
}

/// Read a UTF-8 regular file (without following symlinks) up to `max_bytes`.
pub fn read_private_bounded_string(path: &Path, max_bytes: u64) -> io::Result<String> {
    let bytes = read_private_bounded(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Remove dead-PID owner-owned `.cmcp-{adc,session,list}-<pid>-*` temp directories.
pub fn sweep_stale_temp_dirs() {
    sweep_stale_temp_dirs_in(&std::env::temp_dir());
}

pub fn sweep_stale_temp_dirs_in(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        const PREFIXES: [&str; 3] = [".cmcp-adc-", ".cmcp-session-", ".cmcp-list-"];
        const ESRCH: i32 = 3;
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let euid = current_euid();
        let self_pid = std::process::id();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Some(rest) = PREFIXES.iter().find_map(|p| name_str.strip_prefix(p)) else {
                continue;
            };
            let Some(pid_str) = rest.split('-').next() else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };
            if pid == 0 || pid > i32::MAX as u32 || pid == self_pid {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_dir() || meta.uid() != euid {
                continue;
            }
            // SAFETY: kill(pid, 0) checks process existence without delivering a signal.
            let rc = unsafe { kill(pid as i32, 0) };
            if rc == -1 && io::Error::last_os_error().raw_os_error() == Some(ESRCH) {
                let _ = fs::remove_dir_all(path);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Hold the returned file open for the duration of the transaction.
pub(crate) fn lock_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !is_temp_root(parent) {
            ensure_private_dir(parent)?;
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        #[cfg(target_os = "linux")]
        options.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
        #[cfg(target_os = "macos")]
        options.custom_flags(0x0100 | 0x0004); // O_NOFOLLOW | O_NONBLOCK
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::invalid("lock", "lock target must be a regular file"));
    }
    file.lock()?;
    Ok(file)
}

pub(crate) fn display_path(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        if let Ok(rest) = path.strip_prefix(home) {
            return Path::new("~").join(rest).to_string_lossy().into_owned();
        }
    }
    path.to_string_lossy().into_owned()
}

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub struct PrivateDir(PathBuf);

impl PrivateDir {
    pub fn new(parent: &Path, purpose: &str) -> Result<Self> {
        fs::create_dir_all(parent)?;
        loop {
            let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(
                ".cmcp-{purpose}-{}-{}-{seq}",
                std::process::id(),
                now_millis()
            ));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Preserve a recovery receipt when the caller cannot record its endpoint.
    pub(crate) fn keep(mut self) {
        self.0 = PathBuf::new();
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

struct TempFileGuard(Option<PathBuf>);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

/// Atomically write a file with owner-only (`0600`) permissions on Unix.
pub fn write_atomic_private(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let pid = std::process::id();
    let mut created_dir = false;
    loop {
        let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let staged = parent.join(format!(".cmcp-w-{pid}-{seq}.tmp"));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
            #[cfg(target_os = "linux")]
            options.custom_flags(0o400000); // O_NOFOLLOW
            #[cfg(target_os = "macos")]
            options.custom_flags(0x0100); // O_NOFOLLOW
        }
        match options.open(&staged) {
            Ok(mut file) => {
                let mut guard = TempFileGuard(Some(staged));
                file.write_all(content)?;
                drop(file);
                fs::rename(guard.0.as_ref().unwrap(), path)?;
                guard.0 = None;
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !created_dir => {
                ensure_private_dir(parent)?;
                created_dir = true;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Percent-encode a query parameter value (RFC 3986 unreserved chars preserved).
pub fn encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push_str("%20");
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Generate a collision-resistant human-friendly session name (`colab-<acc>-<short-ts>`).
pub fn generate_session_name(prefix: &str, existing: &[String]) -> String {
    let clean: String = prefix
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    let tag = if clean.is_empty() { "vm" } else { &clean };
    let base_n = now_secs() % 100_000;
    for offset in 0..1000u64 {
        let candidate = format!("c-{tag}-{:05}", (base_n + offset) % 100_000);
        if !existing.iter().any(|s| s == &candidate) {
            return candidate;
        }
    }
    format!("c-{tag}-{}", now_millis() % 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_and_shell_quote_and_redact() {
        assert_eq!(b64_encode(b""), "");
        assert_eq!(b64_encode(b"f"), "Zg==");
        assert_eq!(b64_encode(b"fo"), "Zm8=");
        assert_eq!(b64_encode(b"foo"), "Zm9v");
        assert_eq!(b64_encode(b"hello world"), "aGVsbG8gd29ybGQ=");

        assert_eq!(shell_quote("abc-1.2"), "abc-1.2");
        assert_eq!(shell_quote("a b'c"), "'a b'\"'\"'c'");
        assert!(is_env_key("PLUGIN_INPUT_REPO"));
        assert!(!is_env_key("1BAD"));
        assert!(!is_env_key("BAD-KEY"));

        let sample = format!("{}_{}", "demo", "aaaa1111");
        let input = format!("val={sample} ok");
        let masked = redact_secrets(&input, &[sample]);
        assert_eq!(masked, "val=*** ok");
    }

    #[test]
    fn ensure_private_dir_and_bounded_reads_harden_permissions_and_reject_symlinks() {
        let root = PrivateDir::new(&std::env::temp_dir(), "sec-util").unwrap();
        let dir = root.path().join("nested");
        fs::create_dir(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            ensure_private_dir(&dir).unwrap();
            let mode = fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);

            let target = root.path().join("secret.txt");
            fs::write(&target, b"hello").unwrap();
            let link = root.path().join("link.txt");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(ensure_private_dir(&link).is_err());
            assert!(read_private_bounded(&link, 1024).is_err());
            assert!(lock_file(&link).is_err());
        }
        let big = root.path().join("big.bin");
        fs::write(&big, vec![b'a'; 64]).unwrap();
        assert!(read_private_bounded(&big, 32).is_err());
        assert_eq!(read_private_bounded(&big, 64).unwrap().len(), 64);
    }

    #[test]
    fn sweep_stale_temp_dirs_removes_only_dead_pid_cmcp_dirs() {
        let root = PrivateDir::new(&std::env::temp_dir(), "sec-sweep").unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        let _ = child.wait().unwrap();

        let dead_adc = root.path().join(format!(".cmcp-adc-{dead_pid}-1-0"));
        let dead_sess = root.path().join(format!(".cmcp-session-{dead_pid}-1-0"));
        let dead_list = root.path().join(format!(".cmcp-list-{dead_pid}-1-0"));
        let live_adc = root
            .path()
            .join(format!(".cmcp-adc-{}-1-0", std::process::id()));
        let unrelated = root.path().join(format!("other-{dead_pid}-1-0"));
        for d in [&dead_adc, &dead_sess, &dead_list, &live_adc, &unrelated] {
            fs::create_dir(d).unwrap();
        }
        sweep_stale_temp_dirs_in(root.path());
        assert!(!dead_adc.exists());
        assert!(!dead_sess.exists());
        assert!(!dead_list.exists());
        assert!(live_adc.exists());
        assert!(unrelated.exists());
    }
}
