use std::fs::{self, File};
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{LoomError, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirIdentity {
    pub dev: u64,
    pub ino_hi: u64,
    pub ino_lo: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino_hi: u64,
    pub ino_lo: u64,
    pub mode: u32,
    pub nlink: u64,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapOutcome {
    Swapped,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataClass {
    Security,
    AppOrDesktop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedMetadata {
    pub rel_path: String,
    pub class: MetadataClass,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeSensitivity {
    pub case_insensitive: bool,
    pub unicode_norm_insensitive: bool,
}

/// Durable file barrier: `F_FULLFSYNC` on macOS, `sync_all()` elsewhere.
pub fn sync_file_barrier(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        loop {
            let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) };
            if rc != -1 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            // Fall back to regular fsync only if F_FULLFSYNC is unsupported on this FS.
            if matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL)) {
                return sync_file_regular(file);
            }
            return Err(err);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        file.sync_all()
    }
}

/// Durable directory barrier: `F_FULLFSYNC` on macOS, `fsync` on Linux, no-op on Windows.
pub fn sync_dir_barrier(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let f = File::open(dir)?;
        sync_file_barrier(&f)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Regular file fsync (`libc::fsync` on macOS — NOT `F_FULLFSYNC` — keeping `F_FULLFSYNC`
/// strictly at durability barriers per RFC 0003 §9).
pub fn sync_file_regular(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        loop {
            let rc = unsafe { libc::fsync(file.as_raw_fd()) };
            if rc != -1 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        file.sync_all()
    }
}

/// Regular directory fsync (used for non-barrier staged subdirectories; uses `fsync`, not `F_FULLFSYNC`).
pub fn sync_dir_regular(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let f = File::open(dir)?;
        sync_file_regular(&f)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

pub fn dir_identity_no_follow(path: &Path) -> io::Result<Option<DirIdentity>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Ok(None);
            }
            #[cfg(windows)]
            {
                Ok(Some(windows_file_id_no_follow(path)?))
            }
            #[cfg(not(windows))]
            {
                Ok(Some(dir_identity_from_meta(&meta)))
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
fn windows_wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

#[cfg(windows)]
fn windows_file_id_from_raw_handle(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<DirIdentity> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };
    let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let id_bytes = info.FileId.Identifier;
    let ino_lo = u64::from_le_bytes(id_bytes[0..8].try_into().unwrap());
    let ino_hi = u64::from_le_bytes(id_bytes[8..16].try_into().unwrap());
    Ok(DirIdentity {
        dev: info.VolumeSerialNumber,
        ino_hi,
        ino_lo,
    })
}

#[cfg(windows)]
fn windows_file_id_no_follow(path: &Path) -> io::Result<DirIdentity> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let wide = windows_wide_path(path);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let res = windows_file_id_from_raw_handle(handle);
    unsafe {
        CloseHandle(handle);
    }
    res
}

#[cfg(windows)]
fn windows_list_alternate_streams(path: &Path) -> io::Result<Vec<String>> {
    use windows_sys::Win32::Foundation::{
        ERROR_HANDLE_EOF, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard,
        WIN32_FIND_STREAM_DATA,
    };

    let wide = windows_wide_path(path);
    let mut data: WIN32_FIND_STREAM_DATA = unsafe { std::mem::zeroed() };
    let handle = unsafe {
        FindFirstStreamW(
            wide.as_ptr(),
            FindStreamInfoStandard,
            (&mut data as *mut WIN32_FIND_STREAM_DATA).cast(),
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        if matches!(
            err.raw_os_error().map(|c| c as u32),
            Some(ERROR_HANDLE_EOF | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED)
        ) {
            return Ok(Vec::new());
        }
        return Err(err);
    }

    let mut streams = Vec::new();
    loop {
        let len = data
            .cStreamName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cStreamName.len());
        let name = String::from_utf16_lossy(&data.cStreamName[..len]);
        // Default unnamed file data stream is `::$DATA`; everything else is an ADS.
        if !name.is_empty() && !name.eq_ignore_ascii_case("::$DATA") {
            streams.push(name);
        }
        let ok = unsafe {
            FindNextStreamW(
                handle,
                (&mut data as *mut WIN32_FIND_STREAM_DATA).cast(),
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            unsafe {
                FindClose(handle);
            }
            if err.raw_os_error().map(|c| c as u32) == Some(ERROR_HANDLE_EOF) {
                break;
            }
            return Err(err);
        }
    }
    Ok(streams)
}

pub fn dir_identity_from_meta(meta: &fs::Metadata) -> DirIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        DirIdentity {
            dev: meta.dev(),
            ino_hi: 0,
            ino_lo: meta.ino(),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        DirIdentity {
            dev: 0,
            ino_hi: 0,
            ino_lo: 0,
        }
    }
}

pub fn file_identity_no_follow(path: &Path, meta: &fs::Metadata) -> io::Result<FileIdentity> {
    #[allow(unused_mut)]
    let mut id = file_identity_from_meta(meta);
    #[cfg(windows)]
    {
        let win_id = windows_file_id_no_follow(path)?;
        id.dev = win_id.dev;
        id.ino_hi = win_id.ino_hi;
        id.ino_lo = win_id.ino_lo;
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
    Ok(id)
}

pub fn file_identity_from_handle(file: &File, meta: &fs::Metadata) -> io::Result<FileIdentity> {
    #[allow(unused_mut)]
    let mut id = file_identity_from_meta(meta);
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let win_id = windows_file_id_from_raw_handle(file.as_raw_handle())?;
        id.dev = win_id.dev;
        id.ino_hi = win_id.ino_hi;
        id.ino_lo = win_id.ino_lo;
    }
    #[cfg(not(windows))]
    {
        let _ = file;
    }
    Ok(id)
}

pub fn file_identity_from_meta(meta: &fs::Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileIdentity {
            dev: meta.dev(),
            ino_hi: 0,
            ino_lo: meta.ino(),
            mode: meta.mode(),
            nlink: meta.nlink(),
            size: meta.size(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime_sec: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        FileIdentity {
            dev: 0,
            ino_hi: 0,
            ino_lo: 0,
            mode: meta.file_attributes(),
            nlink: 1,
            size: meta.file_size(),
            mtime_sec: meta.last_write_time() as i64,
            mtime_nsec: 0,
            ctime_sec: meta.creation_time() as i64,
            ctime_nsec: 0,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        FileIdentity {
            dev: 0,
            ino_hi: 0,
            ino_lo: 0,
            mode: 0o644,
            nlink: 1,
            size: meta.len(),
            mtime_sec: 0,
            mtime_nsec: 0,
            ctime_sec: 0,
            ctime_nsec: 0,
        }
    }
}

/// Verify `path` resides on a local filesystem (rejecting NFS, SMB, WebDAV, SSHFS, etc.).
pub fn verify_local_filesystem(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cpath = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            LoomError::SyncPrecondition {
                path: path.to_path_buf(),
                reason: "path contains interior NUL byte".to_owned(),
                help: None,
            }
        })?;
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statfs(cpath.as_ptr(), &mut st) };
        if rc != 0 {
            return Err(LoomError::Io(io::Error::last_os_error()));
        }
        if (st.f_flags & libc::MNT_LOCAL as u32) == 0 {
            return Err(LoomError::SyncPrecondition {
                path: path.to_path_buf(),
                reason: "target resides on a non-local (network/remote) filesystem".to_owned(),
                help: Some("Move the directory to a local filesystem before running `loom sync`.".to_owned()),
            });
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cpath = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            LoomError::SyncPrecondition {
                path: path.to_path_buf(),
                reason: "path contains interior NUL byte".to_owned(),
                help: None,
            }
        })?;
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statfs(cpath.as_ptr(), &mut st) };
        if rc != 0 {
            return Err(LoomError::Io(io::Error::last_os_error()));
        }
        // Reject common remote filesystem magic numbers (NFS, SMB/CIFS, SMB2, FUSE, 9P, AFS).
        const NFS_SUPER_MAGIC: i64 = 0x6969;
        const SMB_SUPER_MAGIC: i64 = 0x517B;
        const CIFS_MAGIC_NUMBER: i64 = 0xFF534D42_u32 as i64;
        const SMB2_MAGIC_NUMBER: i64 = 0xFE534D42_u32 as i64;
        const V9FS_MAGIC: i64 = 0x01021997;
        let ftype = st.f_type as i64;
        if matches!(
            ftype,
            NFS_SUPER_MAGIC
                | SMB_SUPER_MAGIC
                | CIFS_MAGIC_NUMBER
                | SMB2_MAGIC_NUMBER
                | V9FS_MAGIC
        ) {
            return Err(LoomError::SyncPrecondition {
                path: path.to_path_buf(),
                reason: "target resides on a network/remote filesystem".to_owned(),
                help: Some("Move the directory to a local filesystem before running `loom sync`.".to_owned()),
            });
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        Ok(())
    }
}

/// User-available free bytes on the volume containing `path`.
pub fn available_space_bytes(path: &Path) -> Result<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cpath = CString::new(path.as_os_str().as_bytes())
            .map_err(|e| LoomError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
        if rc != 0 {
            return Err(LoomError::Io(io::Error::last_os_error()));
        }
        let avail = (st.f_bavail as u64).saturating_mul(st.f_frsize as u64);
        Ok(avail)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide = windows_wide_path(path);
        let mut free_bytes_available: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_bytes_available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(LoomError::Io(io::Error::last_os_error()));
        }
        Ok(free_bytes_available)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(u64::MAX)
    }
}

/// Check structural flags (immutable/append-only) and special mode bits (`setuid`/`setgid`/`sticky`).
/// These are structural impossibilities and NEVER overridable by `--allow-lossy-metadata`.
pub fn check_structural_mode_and_flags(path: &Path, meta: &fs::Metadata) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = meta.mode();
        if (mode & 0o7000) != 0 {
            return Err(LoomError::SyncPrecondition {
                path: path.to_path_buf(),
                reason: format!(
                    "special mode bits (setuid/setgid/sticky: {:o}) cannot be represented in portable Tree",
                    mode & 0o7777
                ),
                help: Some("Clear special mode bits before running `loom sync`.".to_owned()),
            });
        }
        if meta.file_type().is_dir() && (mode & 0o700) != 0o700 {
            return Err(LoomError::SyncPrecondition {
                path: path.to_path_buf(),
                reason: format!(
                    "directory has non-writable or non-searchable owner mode 0o{:03o} (would wedge cleanup)",
                    mode & 0o777
                ),
                help: Some("Ensure owner read/write/execute permissions (`chmod u+rwx`) before syncing.".to_owned()),
            });
        }
        if meta.file_type().is_file() && (mode & 0o400) == 0 {
            return Err(LoomError::SyncPrecondition {
                path: path.to_path_buf(),
                reason: format!("unreadable file mode 0o{:03o}", mode & 0o777),
                help: Some("Ensure owner read permission (`chmod u+r`) before syncing.".to_owned()),
            });
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::macos::fs::MetadataExt as MacMetaExt;
            let flags = meta.st_flags();
            const FORBIDDEN_FLAGS: u32 =
                libc::UF_IMMUTABLE | libc::SF_IMMUTABLE | libc::UF_APPEND | libc::SF_APPEND;
            if (flags & FORBIDDEN_FLAGS) != 0 {
                return Err(LoomError::SyncPrecondition {
                    path: path.to_path_buf(),
                    reason: format!("file has immutable/append-only BSD flags (0x{flags:x})"),
                    help: Some("Clear immutable/append flags (`chflags nouchg`) before syncing.".to_owned()),
                });
            }
        }
        #[cfg(target_os = "linux")]
        if meta.file_type().is_file() || meta.file_type().is_dir() {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::OpenOptionsExt;
            // `ioctl_iflags(2)`: Linux kernel writes a 32-bit `int` for `FS_IOC_GETFLAGS`.
            const FS_IMMUTABLE_FL: libc::c_int = 0x0000_0010;
            const FS_APPEND_FL: libc::c_int = 0x0000_0020;

            if let Ok(f) = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
            {
                let mut flags: libc::c_int = 0;
                let rc = unsafe { libc::ioctl(f.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) };
                if rc == 0 && (flags & (FS_IMMUTABLE_FL | FS_APPEND_FL)) != 0 {
                    return Err(LoomError::SyncPrecondition {
                        path: path.to_path_buf(),
                        reason: format!(
                            "entry has Linux immutable/append-only flags (0x{flags:x})"
                        ),
                        help: Some(
                            "Clear immutable/append flags (`chattr -i -a`) before syncing."
                                .to_owned(),
                        ),
                    });
                }
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (path, meta);
        Ok(())
    }
}

/// Read current process umask once and cache it (avoids multithreaded `libc::umask` mutation races).
#[cfg(unix)]
pub fn current_umask() -> u32 {
    use std::sync::OnceLock;
    static CACHED_UMASK: OnceLock<u32> = OnceLock::new();
    *CACHED_UMASK.get_or_init(|| unsafe {
        let prev = libc::umask(0o022);
        libc::umask(prev);
        prev as u32
    })
}

/// Inspect three-class host metadata (xattrs, ACLs, owner-restricted modes) for `path`.
/// Returns dropped metadata records when `allow_lossy` is true; otherwise fails closed on Class 2/3.
pub fn check_host_metadata(
    abs_path: &Path,
    rel_path: &str,
    meta: &fs::Metadata,
    allow_lossy: bool,
) -> Result<Vec<DroppedMetadata>> {
    let mut dropped = Vec::new();

    // 1. Check owner-restricted Unix modes (Class 2) for both files and directories that would
    //    widen under active umask on round-trip.
    #[cfg(unix)]
    if meta.file_type().is_file() || meta.file_type().is_dir() {
        use std::os::unix::fs::MetadataExt;
        let orig_perm = meta.mode() & 0o777;
        let umask = current_umask();
        let base_mode = if meta.file_type().is_dir() || (orig_perm & 0o100) != 0 {
            0o777
        } else {
            0o666
        };
        let recreated_perm = base_mode & !umask;
        // If group or other bits would gain access that the original entry withheld, flag Class 2!
        let widened_bits = (recreated_perm & 0o077) & !(orig_perm & 0o077);
        if widened_bits != 0 {
            let detail = format!(
                "owner-restricted mode 0o{orig_perm:03o} would widen to 0o{recreated_perm:03o} under umask 0o{umask:03o}"
            );
            if allow_lossy {
                dropped.push(DroppedMetadata {
                    rel_path: rel_path.to_owned(),
                    class: MetadataClass::Security,
                    detail,
                });
            } else {
                return Err(LoomError::SyncPrecondition {
                    path: abs_path.to_path_buf(),
                    reason: format!("Class 2 security metadata: {detail}"),
                    help: Some(
                        "Pass `--allow-lossy-metadata` to accept widening under the active umask, or adjust permissions first."
                            .to_owned(),
                    ),
                });
            }
        }
    }

    // 2. Check extended attributes (no-follow) on Unix.
    #[cfg(unix)]
    {
        match list_xattrs_no_follow(abs_path) {
            Ok(attrs) => {
                for attr_name in attrs {
                    let Some(name_str) = attr_name.to_str() else {
                        let detail = format!("non-UTF-8 xattr `{attr_name:?}`");
                        if allow_lossy {
                            dropped.push(DroppedMetadata {
                                rel_path: rel_path.to_owned(),
                                class: MetadataClass::AppOrDesktop,
                                detail,
                            });
                            continue;
                        }
                        return Err(LoomError::SyncPrecondition {
                            path: abs_path.to_path_buf(),
                            reason: format!("Class 3 host metadata: {detail}"),
                            help: Some(
                                "Pass `--allow-lossy-metadata` to drop non-canonical xattrs during `loom sync`."
                                    .to_owned(),
                            ),
                        });
                    };

                    match classify_xattr(name_str) {
                        XattrDisposition::IgnoreClass1 => {}
                        XattrDisposition::Reject(class) => {
                            let class_label = match class {
                                MetadataClass::Security => "Class 2 security metadata",
                                MetadataClass::AppOrDesktop => "Class 3 application/desktop metadata",
                            };
                            let detail = format!("xattr `{name_str}`");
                            if allow_lossy {
                                dropped.push(DroppedMetadata {
                                    rel_path: rel_path.to_owned(),
                                    class,
                                    detail,
                                });
                            } else {
                                return Err(LoomError::SyncPrecondition {
                                    path: abs_path.to_path_buf(),
                                    reason: format!("{class_label}: {detail} is not represented in portable Tree"),
                                    help: Some(
                                        "Remove the attribute or pass `--allow-lossy-metadata` to drop and log it."
                                            .to_owned(),
                                    ),
                                });
                            }
                        }
                    }
                }
            }
            Err(e) if is_xattr_unsupported(&e) => {}
            Err(e) => return Err(LoomError::Io(e)),
        }
    }

    // 3. Check macOS extended ACLs (`acl_get_link_np`).
    #[cfg(target_os = "macos")]
    {
        if has_macos_extended_acl(abs_path)? {
            let detail = "macOS extended ACL".to_owned();
            if allow_lossy {
                dropped.push(DroppedMetadata {
                    rel_path: rel_path.to_owned(),
                    class: MetadataClass::Security,
                    detail,
                });
            } else {
                return Err(LoomError::SyncPrecondition {
                    path: abs_path.to_path_buf(),
                    reason: "Class 2 security metadata: macOS extended ACL is not represented in portable Tree".to_owned(),
                    help: Some(
                        "Remove the ACL (`chmod -N`) or pass `--allow-lossy-metadata` to drop and log it."
                            .to_owned(),
                    ),
                });
            }
        }
    }

    // 4. Check Windows alternate data streams (`FindFirstStreamW`, Class 3).
    #[cfg(windows)]
    if meta.file_type().is_file() || meta.file_type().is_dir() {
        for stream_name in windows_list_alternate_streams(abs_path)? {
            let detail = format!("Windows alternate data stream `{stream_name}`");
            if allow_lossy {
                dropped.push(DroppedMetadata {
                    rel_path: rel_path.to_owned(),
                    class: MetadataClass::AppOrDesktop,
                    detail,
                });
            } else {
                return Err(LoomError::SyncPrecondition {
                    path: abs_path.to_path_buf(),
                    reason: format!("Class 3 application/desktop metadata: {detail}"),
                    help: Some(
                        "Remove the alternate data stream or pass `--allow-lossy-metadata` to drop and log it."
                            .to_owned(),
                    ),
                });
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (abs_path, rel_path, meta, allow_lossy);
    }

    Ok(dropped)
}

#[cfg(unix)]
fn list_xattrs_no_follow(path: &Path) -> io::Result<Vec<std::ffi::OsString>> {
    // `xattr::list` uses `listxattr(..., XATTR_NOFOLLOW)` on macOS and `llistxattr` on Linux.
    let iter = xattr::list(path)?;
    Ok(iter.collect())
}

#[cfg(unix)]
enum XattrDisposition {
    IgnoreClass1,
    Reject(MetadataClass),
}

#[cfg(unix)]
fn classify_xattr(name: &str) -> XattrDisposition {
    // Class 1: Kernel-synthesized ambient bookkeeping.
    if matches!(
        name,
        "com.apple.provenance" | "com.apple.macl" | "security.selinux"
    ) {
        return XattrDisposition::IgnoreClass1;
    }
    // Class 2: Security-policy & trust-boundary metadata.
    if matches!(
        name,
        "com.apple.quarantine"
            | "security.capability"
            | "system.posix_acl_access"
            | "system.posix_acl_default"
            | "system.nfs4_acl"
    ) || name.starts_with("security.")
    {
        return XattrDisposition::Reject(MetadataClass::Security);
    }
    // Class 3: Application/user payload & desktop-shell metadata (including com.apple.FinderInfo,
    // com.apple.ResourceFork, user.*, and any unrecognized xattr namespace).
    XattrDisposition::Reject(MetadataClass::AppOrDesktop)
}

#[cfg(unix)]
fn is_xattr_unsupported(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    if let Some(code) = err.raw_os_error() {
        return matches!(code, libc::ENOTSUP | libc::ENOSYS) || code == libc::EOPNOTSUPP;
    }
    false
}

#[cfg(target_os = "macos")]
fn has_macos_extended_acl(path: &Path) -> Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    const ACL_TYPE_EXTENDED: libc::c_int = 0x00000100;
    const ACL_FIRST_ENTRY: libc::c_int = 0;

    unsafe extern "C" {
        fn acl_get_link_np(path_p: *const libc::c_char, type_: libc::c_int) -> *mut libc::c_void;
        fn acl_get_entry(
            acl: *mut libc::c_void,
            entry_id: libc::c_int,
            entry_p: *mut *mut libc::c_void,
        ) -> libc::c_int;
        fn acl_free(obj_p: *mut libc::c_void) -> libc::c_int;
    }

    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| LoomError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
    let acl = unsafe { acl_get_link_np(cpath.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let err = io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(libc::ENOENT | libc::ENOTSUP | libc::EINVAL)
        ) {
            return Ok(false);
        }
        return Err(LoomError::Io(err));
    }
    let mut entry: *mut libc::c_void = std::ptr::null_mut();
    let rc = unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &mut entry) };
    unsafe {
        acl_free(acl);
    }
    Ok(rc == 0)
}

/// Attempt single-syscall atomic directory swap (`renameatx_np(RENAME_SWAP)` on macOS,
/// `renameat2(RENAME_EXCHANGE)` on Linux). Returns `Unsupported` on `ENOTSUP`/`EOPNOTSUPP`/`ENOSYS`/`EINVAL`/`EXDEV`.
pub fn atomic_swap_dirs(target: &Path, stage: &Path) -> Result<SwapOutcome> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        const RENAME_SWAP: libc::c_uint = 0x00000002;
        unsafe extern "C" {
            fn renameatx_np(
                fromfd: libc::c_int,
                from: *const libc::c_char,
                tofd: libc::c_int,
                to: *const libc::c_char,
                flags: libc::c_uint,
            ) -> libc::c_int;
        }
        let c_target = CString::new(target.as_os_str().as_bytes())
            .map_err(|e| LoomError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
        let c_stage = CString::new(stage.as_os_str().as_bytes())
            .map_err(|e| LoomError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
        let rc = unsafe {
            renameatx_np(
                libc::AT_FDCWD,
                c_target.as_ptr(),
                libc::AT_FDCWD,
                c_stage.as_ptr(),
                RENAME_SWAP,
            )
        };
        if rc == 0 {
            return Ok(SwapOutcome::Swapped);
        }
        let err = io::Error::last_os_error();
        if is_atomic_swap_unsupported(&err) {
            return Ok(SwapOutcome::Unsupported);
        }
        Err(LoomError::Io(err))
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        const RENAME_EXCHANGE: libc::c_uint = 2;
        let c_target = CString::new(target.as_os_str().as_bytes())
            .map_err(|e| LoomError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
        let c_stage = CString::new(stage.as_os_str().as_bytes())
            .map_err(|e| LoomError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                c_target.as_ptr(),
                libc::AT_FDCWD,
                c_stage.as_ptr(),
                RENAME_EXCHANGE,
            )
        };
        if rc == 0 {
            return Ok(SwapOutcome::Swapped);
        }
        let err = io::Error::last_os_error();
        if is_atomic_swap_unsupported(&err) {
            return Ok(SwapOutcome::Unsupported);
        }
        Err(LoomError::Io(err))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (target, stage);
        Ok(SwapOutcome::Unsupported)
    }
}

#[cfg(unix)]
fn is_atomic_swap_unsupported(err: &io::Error) -> bool {
    if let Some(code) = err.raw_os_error() {
        return matches!(
            code,
            libc::ENOTSUP | libc::ENOSYS | libc::EINVAL | libc::EXDEV
        ) || code == libc::EOPNOTSUPP;
    }
    false
}

/// Rename `from` -> `to` refusing to overwrite an existing destination (`RENAME_EXCL` on macOS,
/// `RENAME_NOREPLACE` on Linux, absence check + `fs::rename` fallback elsewhere).
pub fn rename_noreplace(from: &Path, to: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        const RENAME_EXCL: libc::c_uint = 0x00000004;
        unsafe extern "C" {
            fn renameatx_np(
                fromfd: libc::c_int,
                from: *const libc::c_char,
                tofd: libc::c_int,
                to: *const libc::c_char,
                flags: libc::c_uint,
            ) -> libc::c_int;
        }
        let c_from = CString::new(from.as_os_str().as_bytes())
            .map_err(|e| LoomError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
        let c_to = CString::new(to.as_os_str().as_bytes())
            .map_err(|e| LoomError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
        let rc = unsafe {
            renameatx_np(
                libc::AT_FDCWD,
                c_from.as_ptr(),
                libc::AT_FDCWD,
                c_to.as_ptr(),
                RENAME_EXCL,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if !is_atomic_swap_unsupported(&err) {
            return Err(LoomError::Io(err));
        }
        if fs::symlink_metadata(to).is_ok() {
            return Err(LoomError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("destination `{}` already exists", to.display()),
            )));
        }
        fs::rename(from, to)?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        const RENAME_NOREPLACE: libc::c_uint = 1;
        let c_from = CString::new(from.as_os_str().as_bytes())
            .map_err(|e| LoomError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
        let c_to = CString::new(to.as_os_str().as_bytes())
            .map_err(|e| LoomError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                c_from.as_ptr(),
                libc::AT_FDCWD,
                c_to.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if !is_atomic_swap_unsupported(&err) {
            return Err(LoomError::Io(err));
        }
        if fs::symlink_metadata(to).is_ok() {
            return Err(LoomError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("destination `{}` already exists", to.display()),
            )));
        }
        fs::rename(from, to)?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
        let w_from = windows_wide_path(from);
        let w_to = windows_wide_path(to);
        // Omitting `MOVEFILE_REPLACE_EXISTING` makes `MoveFileExW` fail with
        // `ERROR_ALREADY_EXISTS` if `to` already exists.
        let ok = unsafe { MoveFileExW(w_from.as_ptr(), w_to.as_ptr(), MOVEFILE_WRITE_THROUGH) };
        if ok == 0 {
            return Err(LoomError::Io(io::Error::last_os_error()));
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        if fs::symlink_metadata(to).is_ok() {
            return Err(LoomError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("destination `{}` already exists", to.display()),
            )));
        }
        fs::rename(from, to)?;
        Ok(())
    }
}

/// Empirically probe the target staging directory for case-insensitivity and
/// Unicode NFC/NFD normalization-insensitivity (RFC 0002 §5).
pub fn probe_volume_sensitivity(staging_dir: &Path) -> io::Result<VolumeSensitivity> {
    let probe_lower = staging_dir.join(".loom-probe-a");
    let probe_upper = staging_dir.join(".loom-probe-A");
    File::create(&probe_lower)?;
    let case_insensitive = probe_upper.exists();
    let _ = fs::remove_file(&probe_lower);

    // NFC "é" (U+00E9) vs NFD "e\u{0301}"
    let probe_nfc = staging_dir.join(".loom-probe-\u{00e9}");
    let probe_nfd = staging_dir.join(".loom-probe-e\u{0301}");
    let unicode_norm_insensitive = match File::create(&probe_nfc) {
        Ok(_) => {
            let collides = probe_nfd.exists();
            let _ = fs::remove_file(&probe_nfc);
            collides
        }
        Err(_) => false,
    };

    Ok(VolumeSensitivity {
        case_insensitive,
        unicode_norm_insensitive,
    })
}
