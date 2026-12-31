//! HTTP `Range` 206 零拷贝异步流、受约束的本地文件读取与 `.strm` 302 辅助。
//!
//! 所有本地文件打开都重新校验逐级组件无 symlink、`O_NOFOLLOW | O_NONBLOCK`、
//! canonical 根目录 containment 与常规文件；流式响应使用恒定 256 KiB 缓冲区，
//! 不整文件入内存。

use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Component, Path, PathBuf};

use axum::body::{Body, Bytes};
use axum::http::header;
use axum::http::{HeaderValue, Response, StatusCode};
use bytes::BytesMut;
use omni_storage::LibraryRoot;
use tokio::sync::OwnedSemaphorePermit;

use crate::StrmTarget;

use crate::{EmbyError, read_strm_file_contained};

/// 流式读取使用的固定缓冲区大小（256 KiB）。
pub(crate) const STREAM_BUFFER_BYTES: usize = 256 * 1024;

/// 已通过安全校验并打开的本地媒体文件。
pub struct LocalMediaFile {
    /// 已打开的文件句柄。
    pub file: std::fs::File,
    /// 文件字节数。
    pub len: u64,
    /// 依据扩展名推断的 Content-Type。
    pub content_type: &'static str,
}

/// 去掉根路径末尾的路径分隔符与重复分隔符（保留 `/` 或 `C:\` 这类裸根）。
///
/// Unix 上 `openat(..., O_NOFOLLOW)` 遇到末尾带 `/` 的 symlink 路径会跟随链接，
/// 因此所有根目录打开/校验前必须先归一化，确保 `O_NOFOLLOW | O_DIRECTORY` 检查的是
/// 根目录本身而不是其目标。
pub fn normalize_root_path(root: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in root.components() {
        normalized.push(component.as_os_str());
    }
    normalized
}

/// 判断路径是否为 UNC/设备风格路径。
///
/// 组件级校验：Windows 上仅拒绝 `UNC`、`VerbatimUNC`、`DeviceNS` 前缀，显式放行
/// `VerbatimDisk`（如 `\\?\C:\...`）；其余平台按原始字节前缀拒绝 `\\` 与 `//`。
pub(crate) fn is_unc_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            match prefix.kind() {
                Prefix::VerbatimDisk(_) => return false,
                Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..) => return true,
                _ => {}
            }
        }
    }
    let raw = path.as_os_str().as_encoded_bytes();
    raw.starts_with(b"\\\\") || raw.starts_with(b"//")
}

/// 判断元数据是否带 Windows reparse point 属性（junction/symlink 等）。
pub(crate) fn has_reparse_point(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

/// 拒绝相对 `root` 的任一路径组件（含最终组件）为 symlink / reparse point。
///
/// Unix 使用逐级 `openat(..., O_NOFOLLOW)` 的 fd-relative 遍历：根目录自身也以
/// `O_NOFOLLOW | O_DIRECTORY` 打开，因此根目录被替换为 symlink 会直接失败；同时
/// 仍允许 OS 级祖先 symlink（如 macOS 的 `/var -> /private/var`）。校验与后续使用
/// 之间不再依赖路径重解析，不存在路径级 TOCTOU。
pub(crate) fn ensure_no_symlink_components(root: &Path, path: &Path) -> Result<(), EmbyError> {
    if is_unc_path(root) || is_unc_path(path) {
        return Err(EmbyError::Forbidden);
    }
    let root = normalize_root_path(root);
    #[cfg(unix)]
    {
        ensure_no_symlink_unix(&root, path)
    }
    #[cfg(windows)]
    {
        ensure_no_symlink_windows(&root, path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        ensure_no_symlink_fallback(root, path)
    }
}

#[cfg(not(unix))]
fn map_io_error(error: std::io::Error) -> EmbyError {
    if error.kind() == std::io::ErrorKind::NotFound {
        EmbyError::NotFound
    } else {
        EmbyError::Io(error)
    }
}

/// 判断原始路径字节是否为路径分隔符（Unix 仅 `/`；Windows 同时接受 `/` 与 `\`）。
#[cfg(unix)]
fn is_path_separator(byte: u8) -> bool {
    byte == b'/'
}

/// 判断原始路径字节是否为路径分隔符（Unix 仅 `/`；Windows 同时接受 `/` 与 `\`）。
#[cfg(not(unix))]
fn is_path_separator(byte: u8) -> bool {
    byte == b'/' || byte == b'\\'
}

/// 拒绝相对路径中的 `.`、`..`、空段与末尾分隔符（按原始字节，`Path::components`
/// 会折叠重复/末尾分隔符，不能依赖它发现这些非法输入）。
fn validate_relative_bytes(raw: &[u8]) -> Result<(), EmbyError> {
    if raw.is_empty() {
        return Err(EmbyError::Forbidden);
    }
    if raw.last().is_some_and(|byte| is_path_separator(*byte)) {
        return Err(EmbyError::Forbidden);
    }
    if raw
        .split(|byte| is_path_separator(*byte))
        .any(|segment| segment.is_empty() || segment == b"." || segment == b"..")
    {
        return Err(EmbyError::Forbidden);
    }
    Ok(())
}

/// 计算 `path` 相对 `root` 的普通路径组件（仅 `Normal`；拒绝 `.`、`..`、空段、
/// 末尾分隔符与根前缀）。
fn relative_components(root: &Path, path: &Path) -> Result<Vec<std::ffi::OsString>, EmbyError> {
    let root = normalize_root_path(root);
    let (base, relative) = match path.strip_prefix(&root) {
        Ok(relative) => (root.clone(), relative.to_path_buf()),
        Err(_) => {
            let canonical_root = std::fs::canonicalize(&root).map_err(|_| EmbyError::NotFound)?;
            let relative = path
                .strip_prefix(&canonical_root)
                .map_err(|_| EmbyError::Forbidden)?
                .to_path_buf();
            (canonical_root, relative)
        }
    };
    // `Path::strip_prefix` 按组件归一化，会吞掉末尾/重复分隔符；必须直接检查原始
    // 路径字节才能拒绝 `a/`、`a//b`、`./a` 等输入。
    let base_bytes = base.as_os_str().as_encoded_bytes();
    let path_bytes = path.as_os_str().as_encoded_bytes();
    let raw_relative = path_bytes
        .strip_prefix(base_bytes)
        .ok_or(EmbyError::Forbidden)?;
    let raw_relative = if raw_relative
        .first()
        .is_some_and(|byte| is_path_separator(*byte))
    {
        &raw_relative[1..]
    } else {
        raw_relative
    };
    validate_relative_bytes(raw_relative)?;
    validate_relative_bytes(relative.as_os_str().as_encoded_bytes())?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_os_string()),
            // `.`、`..`、根/前缀组件一律拒绝（路径必须以普通文件名段组成）。
            _ => return Err(EmbyError::Forbidden),
        }
    }
    if parts.is_empty() {
        return Err(EmbyError::Forbidden);
    }
    Ok(parts)
}

#[cfg(unix)]
fn map_rustix_error(error: rustix::io::Errno) -> EmbyError {
    match error {
        rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR => EmbyError::Forbidden,
        rustix::io::Errno::NOENT => EmbyError::NotFound,
        other => EmbyError::Io(other.into()),
    }
}

/// 根目录身份 `(dev, ino)`，用于确认扫描开始与清理前看到的是同一个目录 inode。
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RootIdentity {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
}

/// 已用 `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` 打开的根目录句柄及其身份。
#[cfg(unix)]
pub(crate) struct OpenedRoot {
    pub(crate) fd: std::os::fd::OwnedFd,
    pub(crate) identity: RootIdentity,
}

#[cfg(unix)]
fn open_root_dir_fd(root: &Path) -> Result<std::os::fd::OwnedFd, EmbyError> {
    use std::os::unix::ffi::OsStrExt as _;
    let normalized = normalize_root_path(root);
    let c_root = std::ffi::CString::new(normalized.as_os_str().as_bytes())
        .map_err(|_| EmbyError::Forbidden)?;
    let flags = rustix::fs::OFlags::RDONLY
        | rustix::fs::OFlags::DIRECTORY
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::CLOEXEC;
    rustix::fs::openat(
        rustix::fs::CWD,
        c_root.as_c_str(),
        flags,
        rustix::fs::Mode::empty(),
    )
    .map_err(map_rustix_error)
}

/// 打开根目录自身（不跟随 symlink）并记录 `(dev, ino)`。
///
/// 调用方在持有该 fd 期间可确认路径上的根目录未被替换；清理前重新调用本函数并
/// 比较身份即可发现替换。
#[cfg(unix)]
pub(crate) fn open_root_dir(root: &Path) -> Result<OpenedRoot, EmbyError> {
    use std::os::unix::fs::MetadataExt as _;
    let normalized = normalize_root_path(root);
    let fd = open_root_dir_fd(&normalized)?;
    let cloned = fd.try_clone().map_err(EmbyError::Io)?;
    let metadata = std::fs::File::from(cloned)
        .metadata()
        .map_err(EmbyError::Io)?;
    let identity = RootIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    };
    Ok(OpenedRoot { fd, identity })
}

#[cfg(unix)]
fn open_dir_component(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> Result<std::os::fd::OwnedFd, EmbyError> {
    use std::os::unix::ffi::OsStrExt as _;
    let c_name = std::ffi::CString::new(name.as_bytes()).map_err(|_| EmbyError::Forbidden)?;
    let flags = rustix::fs::OFlags::RDONLY
        | rustix::fs::OFlags::DIRECTORY
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::CLOEXEC;
    rustix::fs::openat(dir, c_name.as_c_str(), flags, rustix::fs::Mode::empty())
        .map_err(map_rustix_error)
}

#[cfg(unix)]
fn open_leaf_component(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> Result<std::fs::File, EmbyError> {
    use std::os::unix::ffi::OsStrExt as _;
    let c_name = std::ffi::CString::new(name.as_bytes()).map_err(|_| EmbyError::Forbidden)?;
    let flags = rustix::fs::OFlags::RDONLY
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::NONBLOCK
        | rustix::fs::OFlags::CLOEXEC;
    let fd = rustix::fs::openat(dir, c_name.as_c_str(), flags, rustix::fs::Mode::empty())
        .map_err(map_rustix_error)?;
    Ok(std::fs::File::from(fd))
}

#[cfg(unix)]
fn ensure_no_symlink_unix(root: &Path, path: &Path) -> Result<(), EmbyError> {
    let root = normalize_root_path(root);
    let opened = open_root_dir(&root)?;
    let parts = relative_components(&root, path)?;
    let (leaf, directories) = parts.split_last().ok_or(EmbyError::Forbidden)?;
    let mut current = opened.fd;
    for directory in directories {
        current = open_dir_component(&current, directory)?;
    }
    let _leaf = open_leaf_component(&current, leaf)?;
    Ok(())
}

/// 逐级 `openat(O_NOFOLLOW)` 打开根目录内普通文件；返回的句柄即校验结果，调用方
/// 直接复用该句柄读取/探测，不存在“先校验路径再按路径重开”的 TOCTOU 窗口。
#[cfg(unix)]
fn open_contained_handle_unix(root: &Path, path: &Path) -> Result<std::fs::File, EmbyError> {
    let root = normalize_root_path(root);
    let opened = open_root_dir(&root)?;
    let parts = relative_components(&root, path)?;
    let (leaf, directories) = parts.split_last().ok_or(EmbyError::Forbidden)?;
    let mut current = opened.fd;
    for directory in directories {
        current = open_dir_component(&current, directory)?;
    }
    let file = open_leaf_component(&current, leaf)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(EmbyError::Forbidden);
    }
    Ok(file)
}

#[cfg(windows)]
fn open_root_dir_windows(root: &Path) -> Result<std::fs::File, EmbyError> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let root = normalize_root_path(root);
    let root_metadata = std::fs::symlink_metadata(&root).map_err(map_io_error)?;
    if root_metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !root_metadata.is_dir()
    {
        return Err(EmbyError::Forbidden);
    }
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let handle = options.open(&root).map_err(map_io_error)?;
    let metadata = handle.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_dir() {
        return Err(EmbyError::Forbidden);
    }
    Ok(handle)
}

#[cfg(windows)]
fn ensure_no_symlink_windows(root: &Path, path: &Path) -> Result<(), EmbyError> {
    use std::os::windows::fs::MetadataExt as _;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let root = normalize_root_path(root);
    let _root_handle = open_root_dir_windows(&root)?;
    let canonical_root = std::fs::canonicalize(&root).map_err(|_| EmbyError::NotFound)?;
    let parts = relative_components(&root, path)?;
    let mut current = root.clone();
    for part in parts {
        current.push(part);
        let metadata = std::fs::symlink_metadata(&current).map_err(map_io_error)?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(EmbyError::Forbidden);
        }
    }
    let canonical_path = std::fs::canonicalize(path).map_err(|_| EmbyError::NotFound)?;
    if canonical_path == canonical_root || !canonical_path.starts_with(&canonical_root) {
        return Err(EmbyError::Forbidden);
    }
    let canonical_root_after = std::fs::canonicalize(&root).map_err(|_| EmbyError::NotFound)?;
    if canonical_root_after != canonical_root {
        return Err(EmbyError::Forbidden);
    }
    Ok(())
}

/// Windows：拒绝 reparse point 根/组件/叶子，使用 `FILE_FLAG_OPEN_REPARSE_POINT`
/// 打开句柄，并在打开前后都复核 containment 与句柄属性。
///
/// 纯安全 Rust（workspace 级 `unsafe_code = "forbid"`）无法在 Windows 上调用
/// `NtCreateFile` 以父目录句柄 + 相对路径打开目标，因此这里只能在路径层面检查
/// reparse point、用 `FILE_FLAG_OPEN_REPARSE_POINT` 打开根/目标句柄并复核属性与
/// canonical containment。路径解析与打开之间仍存在极窄的 TOCTOU 窗口；所有可见的
/// reparse point 都会 fail-closed，且打开前后 canonical root 不一致会拒绝请求。
/// 要彻底消除该窗口需要允许 unsafe 的 `NtCreateFile`/relative open，这与本
/// workspace 的 `unsafe_code = "forbid"` 约束冲突，故明确记录此上限。
#[cfg(windows)]
fn open_contained_handle_windows(root: &Path, path: &Path) -> Result<std::fs::File, EmbyError> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let root = normalize_root_path(root);
    let root_handle = open_root_dir_windows(&root)?;
    let canonical_root_before = std::fs::canonicalize(&root).map_err(|_| EmbyError::NotFound)?;
    let parts = relative_components(&root, path)?;
    let mut candidate = root.clone();
    for part in parts {
        candidate.push(part);
        let metadata = std::fs::symlink_metadata(&candidate).map_err(map_io_error)?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(EmbyError::Forbidden);
        }
    }
    let canonical_path_before =
        std::fs::canonicalize(&candidate).map_err(|_| EmbyError::NotFound)?;
    if canonical_path_before == canonical_root_before
        || !canonical_path_before.starts_with(&canonical_root_before)
    {
        return Err(EmbyError::Forbidden);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(&candidate).map_err(map_io_error)?;
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_file() {
        return Err(EmbyError::Forbidden);
    }
    let canonical_root_after = std::fs::canonicalize(&root).map_err(|_| EmbyError::NotFound)?;
    let canonical_path_after =
        std::fs::canonicalize(&candidate).map_err(|_| EmbyError::NotFound)?;
    if canonical_root_after != canonical_root_before
        || canonical_path_after != canonical_path_before
        || canonical_path_after == canonical_root_after
        || !canonical_path_after.starts_with(&canonical_root_after)
    {
        return Err(EmbyError::Forbidden);
    }
    let root_handle_metadata = root_handle.metadata()?;
    if root_handle_metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !root_handle_metadata.is_dir()
    {
        return Err(EmbyError::Forbidden);
    }
    Ok(file)
}

#[cfg(not(any(unix, windows)))]
fn ensure_no_symlink_fallback(root: &Path, path: &Path) -> Result<(), EmbyError> {
    let root_metadata = std::fs::symlink_metadata(root).map_err(map_io_error)?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err(EmbyError::Forbidden);
    }
    let canonical_root = std::fs::canonicalize(root).map_err(|_| EmbyError::NotFound)?;
    let (base, relative) = match path.strip_prefix(root) {
        Ok(relative) => (root.to_path_buf(), relative.to_path_buf()),
        Err(_) => (
            canonical_root.clone(),
            path.strip_prefix(&canonical_root)
                .map_err(|_| EmbyError::Forbidden)?
                .to_path_buf(),
        ),
    };
    if relative.as_os_str().is_empty() {
        return Err(EmbyError::Forbidden);
    }
    let mut current = base;
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                current.push(part);
                let metadata = std::fs::symlink_metadata(&current).map_err(map_io_error)?;
                if metadata.file_type().is_symlink() || has_reparse_point(&metadata) {
                    return Err(EmbyError::Forbidden);
                }
            }
            Component::CurDir => {}
            _ => return Err(EmbyError::Forbidden),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn open_contained_handle_fallback(root: &Path, path: &Path) -> Result<std::fs::File, EmbyError> {
    let canonical = ensure_contained(root, path)?;
    let metadata = std::fs::symlink_metadata(&canonical).map_err(map_io_error)?;
    if metadata.file_type().is_symlink() || has_reparse_point(&metadata) || !metadata.is_file() {
        return Err(EmbyError::Forbidden);
    }
    std::fs::OpenOptions::new()
        .read(true)
        .open(&canonical)
        .map_err(EmbyError::Io)
}

/// 打开根目录内的普通文件并返回已验证的句柄（Unix 为 fd-relative 无 TOCTOU）。
pub fn open_contained_handle(root: &Path, path: &Path) -> Result<std::fs::File, EmbyError> {
    if is_unc_path(root) || is_unc_path(path) {
        return Err(EmbyError::Forbidden);
    }
    let root = normalize_root_path(root);
    #[cfg(unix)]
    {
        open_contained_handle_unix(&root, path)
    }
    #[cfg(windows)]
    {
        open_contained_handle_windows(&root, path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        open_contained_handle_fallback(&root, path)
    }
}

/// 校验 `path` 位于 `root` 内：逐级组件拒绝 symlink，并做 canonicalize containment
/// 双重验证（且不等于根目录本身）。
#[cfg(any(not(any(unix, windows)), test))]
pub(crate) fn ensure_contained(root: &Path, path: &Path) -> Result<std::path::PathBuf, EmbyError> {
    if is_unc_path(root) || is_unc_path(path) {
        return Err(EmbyError::Forbidden);
    }
    let root = normalize_root_path(root);
    ensure_no_symlink_components(&root, path)?;
    let canonical_root = std::fs::canonicalize(&root).map_err(|_| EmbyError::NotFound)?;
    let canonical_path = std::fs::canonicalize(path).map_err(|_| EmbyError::NotFound)?;
    if canonical_path == canonical_root || !canonical_path.starts_with(&canonical_root) {
        return Err(EmbyError::Forbidden);
    }
    Ok(canonical_path)
}

/// 打开根目录内的本地媒体文件，用于 Range 流式响应。
pub fn open_contained_file(root: &Path, path: &Path) -> Result<LocalMediaFile, EmbyError> {
    let file = open_contained_handle(root, path)?;
    let len = file.metadata()?.len();
    let content_type = media_content_type(
        path.extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default(),
    );
    Ok(LocalMediaFile {
        file,
        len,
        content_type,
    })
}

/// 有界读取根目录内的本地文件（字幕/图片等），拒绝 symlink、非普通文件与超限文件。
pub fn read_contained_bounded(
    root: &Path,
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, EmbyError> {
    let file = open_contained_handle(root, path)?;
    let len = file.metadata()?.len();
    if len > max_bytes {
        return Err(EmbyError::BadRequest);
    }
    let mut bytes = Vec::new();
    (&file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(EmbyError::Io)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(EmbyError::BadRequest);
    }
    Ok(bytes)
}

/// 校验 `.strm` 条目并返回重定向目标（重新执行白名单校验，绝不代拉流量）。
pub(crate) fn resolve_strm_target(
    root: &LibraryRoot,
    path: &Path,
) -> Result<StrmTarget, EmbyError> {
    if !root.strm_enabled {
        return Err(EmbyError::Forbidden);
    }
    read_strm_file_contained(Path::new(&root.path), path, &root.strm_allowed_hosts).map_err(
        |error| {
            tracing::debug!(
                "emby strm redirect rejected: {} ({})",
                omni_core::REDACTED,
                error
            );
            EmbyError::Forbidden
        },
    )
}

/// 按扩展名返回媒体 Content-Type。
pub fn media_content_type(extension: &str) -> &'static str {
    match extension.to_ascii_lowercase().as_str() {
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mp4" | "m4v" | "mov" => "video/mp4",
        "avi" => "video/x-msvideo",
        "ts" => "video/mp2t",
        "m4b" | "m4a" => "audio/mp4",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "opus" => "audio/opus",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "ass" | "ssa" => "text/x-ssa",
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        "sup" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

/// 根据文件头魔数识别图片 MIME（绝不信任扩展名或标签自报值）。
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else if bytes.len() >= 8
        && bytes[0] == 0x89
        && bytes[1] == b'P'
        && bytes[2] == b'N'
        && bytes[3] == b'G'
        && bytes[4] == 0x0D
        && bytes[5] == 0x0A
        && bytes[6] == 0x1A
        && bytes[7] == 0x0A
    {
        Some("image/png")
    } else if bytes.len() >= 12
        && bytes.starts_with(b"RIFF")
        && bytes.get(8..12) == Some(b"WEBP".as_slice())
    {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

/// 单区间 Range 解析结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeOutcome {
    /// 无 Range 头或非 `bytes` 单位：返回完整 200 响应。
    Full,
    /// 合法单区间（闭区间，已按文件长度截断）。
    Partial {
        /// 起始字节偏移。
        start: u64,
        /// 结束字节偏移（含）。
        end: u64,
    },
    /// 不可满足（返回 416）。
    Unsatisfiable,
}

/// 解析 `Range` 请求头（仅支持单个 `bytes` 区间）。
pub fn resolve_range(header_value: Option<&str>, len: u64) -> RangeOutcome {
    let Some(raw) = header_value else {
        return RangeOutcome::Full;
    };
    let trimmed = raw.trim();
    let Some(spec) = trimmed
        .strip_prefix("bytes=")
        .or_else(|| trimmed.strip_prefix("BYTES="))
    else {
        return RangeOutcome::Full;
    };
    if spec.contains(',') {
        return RangeOutcome::Unsatisfiable;
    }
    let spec = spec.trim();
    let Some((start_part, end_part)) = spec.split_once('-') else {
        return RangeOutcome::Unsatisfiable;
    };
    let start_part = start_part.trim();
    let end_part = end_part.trim();
    if start_part.is_empty() {
        let Ok(suffix) = end_part.parse::<u64>() else {
            return RangeOutcome::Unsatisfiable;
        };
        if suffix == 0 || len == 0 {
            return RangeOutcome::Unsatisfiable;
        }
        let start = len.saturating_sub(suffix);
        return RangeOutcome::Partial {
            start,
            end: len - 1,
        };
    }
    let Ok(start) = start_part.parse::<u64>() else {
        return RangeOutcome::Unsatisfiable;
    };
    if len == 0 || start >= len {
        return RangeOutcome::Unsatisfiable;
    }
    let end = if end_part.is_empty() {
        len - 1
    } else {
        let Ok(requested_end) = end_part.parse::<u64>() else {
            return RangeOutcome::Unsatisfiable;
        };
        if requested_end < start {
            return RangeOutcome::Unsatisfiable;
        }
        requested_end.min(len - 1)
    };
    RangeOutcome::Partial { start, end }
}

fn header_value(raw: &str) -> Option<HeaderValue> {
    HeaderValue::from_str(raw).ok()
}

/// 构造 200/206/416 响应；`head_only` 时不发送响应体。
///
/// `permit`（若提供）会被移入流式响应体：在文件传输完成、客户端断开或响应体被
/// 丢弃之前一直持有，从而把并发文件句柄/256 KiB 缓冲区严格限制在信号量额度内。
pub fn build_stream_response(
    mut file: std::fs::File,
    len: u64,
    content_type: &'static str,
    range_header: Option<&str>,
    head_only: bool,
    permit: Option<OwnedSemaphorePermit>,
) -> Response<Body> {
    let outcome = resolve_range(range_header, len);
    match outcome {
        RangeOutcome::Unsatisfiable => {
            drop(permit);
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            let headers = response.headers_mut();
            headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            if let Some(value) = header_value(&format!("bytes */{len}")) {
                headers.insert(header::CONTENT_RANGE, value);
            }
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
            response
        }
        RangeOutcome::Full => {
            let response_len = len;
            let body = if head_only {
                drop(permit);
                Body::empty()
            } else {
                stream_body(tokio::fs::File::from_std(file), len, permit)
            };
            let mut response = Response::new(body);
            *response.status_mut() = StatusCode::OK;
            let headers = response.headers_mut();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            if let Some(value) = header_value(&response_len.to_string()) {
                headers.insert(header::CONTENT_LENGTH, value);
            }
            response
        }
        RangeOutcome::Partial { start, end } => {
            let response_len = end - start + 1;
            if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
                drop(permit);
                let mut response = Response::new(Body::empty());
                *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                return response;
            }
            let body = if head_only {
                drop(permit);
                Body::empty()
            } else {
                let file = tokio::fs::File::from_std(file);
                stream_body(file, response_len, permit)
            };
            let mut response = Response::new(body);
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            let headers = response.headers_mut();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            if let Some(value) = header_value(&format!("bytes {start}-{end}/{len}")) {
                headers.insert(header::CONTENT_RANGE, value);
            }
            if let Some(value) = header_value(&response_len.to_string()) {
                headers.insert(header::CONTENT_LENGTH, value);
            }
            response
        }
    }
}

/// 将整段字节响应体与信号量许可绑定：许可在响应体被完整消费或丢弃前一直持有。
///
/// 入参 `Vec` 只做一次 `Bytes::from` 所有权转移（不复制），随后按
/// `STREAM_BUFFER_BYTES` 惰性 `split_to` 切片，不在构造时预切分或拷贝。
pub fn permit_bytes_body(bytes: Vec<u8>, permit: OwnedSemaphorePermit) -> Body {
    let stream = futures_util::stream::unfold(
        (Bytes::from(bytes), permit),
        |(mut remaining, permit)| async move {
            if remaining.is_empty() {
                return None;
            }
            let chunk = remaining.split_to(remaining.len().min(STREAM_BUFFER_BYTES));
            Some((Ok::<_, std::io::Error>(chunk), (remaining, permit)))
        },
    );
    Body::from_stream(stream)
}

fn stream_body(
    file: tokio::fs::File,
    remaining: u64,
    permit: Option<OwnedSemaphorePermit>,
) -> Body {
    let stream = futures_util::stream::unfold(
        (
            file,
            remaining,
            BytesMut::with_capacity(STREAM_BUFFER_BYTES),
            permit,
        ),
        |(mut file, remaining, mut buffer, permit)| async move {
            if remaining == 0 {
                return None;
            }
            let max_read = usize::try_from(remaining.min(STREAM_BUFFER_BYTES as u64))
                .unwrap_or(STREAM_BUFFER_BYTES);
            // 复用同一块 `BytesMut`：容量不足时按整块 256 KiB 预留；尾块用 `take`
            // 把本轮读取限制在 `remaining` 内。`read_buf` 直接写入空闲容量，
            // `split().freeze()` 把已填充区间零拷贝转为共享 `Bytes`。
            if buffer.capacity() < max_read {
                buffer.reserve(STREAM_BUFFER_BYTES);
            }
            let mut limited = tokio::io::AsyncReadExt::take(&mut file, max_read as u64);
            match tokio::io::AsyncReadExt::read_buf(&mut limited, &mut buffer).await {
                Ok(0) => None,
                Ok(read) => {
                    let chunk = buffer.split().freeze();
                    Some((
                        Ok::<_, std::io::Error>(chunk),
                        (file, remaining.saturating_sub(read as u64), buffer, permit),
                    ))
                }
                Err(error) => Some((Err(error), (file, 0, buffer, permit))),
            }
        },
    );
    Body::from_stream(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt as _;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omni-emby-stream-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir is created");
        dir
    }

    /// 确定性伪随机载荷，避免整段重复字节掩盖偏移/切片错误。
    fn pseudo_random_payload(len: usize) -> Vec<u8> {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut payload = Vec::with_capacity(len);
        for _ in 0..len {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            payload.push((state >> 33) as u8);
        }
        payload
    }

    /// 写入临时根目录内的媒体文件，返回 `(临时目录, 根目录, 文件路径)`。
    fn write_media_file(
        tag: &str,
        payload: &[u8],
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let dir = temp_dir(tag);
        let root = dir.join("root");
        std::fs::create_dir_all(&root).expect("root");
        let path = root.join("movie.mkv");
        std::fs::write(&path, payload).expect("write media");
        (dir, root, path)
    }

    #[test]
    fn range_full_when_absent_or_unknown_unit() {
        assert_eq!(resolve_range(None, 100), RangeOutcome::Full);
        assert_eq!(resolve_range(Some("items=0-1"), 100), RangeOutcome::Full);
    }

    #[test]
    fn range_single_interval_variants() {
        assert_eq!(
            resolve_range(Some("bytes=0-15"), 100),
            RangeOutcome::Partial { start: 0, end: 15 }
        );
        assert_eq!(
            resolve_range(Some("bytes=10-"), 100),
            RangeOutcome::Partial { start: 10, end: 99 }
        );
        assert_eq!(
            resolve_range(Some("bytes=-16"), 100),
            RangeOutcome::Partial { start: 84, end: 99 }
        );
        assert_eq!(
            resolve_range(Some("bytes=-200"), 100),
            RangeOutcome::Partial { start: 0, end: 99 }
        );
        assert_eq!(
            resolve_range(Some("bytes=50-500"), 100),
            RangeOutcome::Partial { start: 50, end: 99 }
        );
        assert_eq!(
            resolve_range(Some("bytes=0-0"), 1),
            RangeOutcome::Partial { start: 0, end: 0 }
        );
    }

    #[test]
    fn range_unsatisfiable_cases() {
        assert_eq!(
            resolve_range(Some("bytes=100-"), 100),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            resolve_range(Some("bytes=100-200"), 100),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            resolve_range(Some("bytes=5-2"), 100),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            resolve_range(Some("bytes=-0"), 100),
            RangeOutcome::Unsatisfiable
        );
        assert_eq_unsatisfiable("bytes=0-1,3-4", 100);
        assert_eq!(
            resolve_range(Some("bytes=0-"), 0),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            resolve_range(Some("bytes=abc-def"), 100),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            resolve_range(Some("bytes=5"), 100),
            RangeOutcome::Unsatisfiable
        );
    }

    fn assert_eq_unsatisfiable(raw: &str, len: u64) {
        assert_eq!(resolve_range(Some(raw), len), RangeOutcome::Unsatisfiable);
    }

    #[test]
    fn image_magic_sniffing() {
        assert_eq!(
            sniff_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(sniff_image_mime(b"RIFF1234WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image_mime(b"GIF89a"), Some("image/gif"));
        assert_eq!(sniff_image_mime(b"not an image"), None);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_components_even_when_target_stays_inside_root() {
        let dir = temp_dir("symlink-inside");
        let root = dir.join("root");
        let subdir = root.join("sub");
        std::fs::create_dir_all(&subdir).expect("subdir");
        std::fs::write(subdir.join("inside.txt"), b"hello").expect("inside write");
        std::fs::write(root.join("target.txt"), b"target").expect("target write");

        // 文件 symlink 指向根目录内部文件：必须拒绝。
        std::os::unix::fs::symlink(root.join("target.txt"), root.join("file-link.txt"))
            .expect("file symlink");
        assert!(matches!(
            read_contained_bounded(&root, &root.join("file-link.txt"), 16),
            Err(EmbyError::Forbidden)
        ));

        // 目录 symlink 指向根目录内部目录：必须拒绝，不能因 canonicalize 仍在根内而放行。
        std::os::unix::fs::symlink(&subdir, root.join("dir-link")).expect("dir symlink");
        assert!(matches!(
            read_contained_bounded(&root, &root.join("dir-link").join("inside.txt"), 16),
            Err(EmbyError::Forbidden)
        ));
        assert!(matches!(
            open_contained_file(&root, &root.join("dir-link").join("inside.txt")),
            Err(EmbyError::Forbidden)
        ));
        // 正常路径仍可读取。
        assert_eq!(
            read_contained_bounded(&root, &subdir.join("inside.txt"), 16).expect("direct read"),
            b"hello"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn unc_path_detection_is_component_aware() {
        assert!(is_unc_path(Path::new(r"\\server\share\x.mkv")));
        assert!(is_unc_path(Path::new("//server/share/x.mkv")));
        assert!(is_unc_path(Path::new(r"\\?\UNC\server\share\x.mkv")));
        assert!(is_unc_path(Path::new(r"\\?\GLOBALROOT\Device\x.mkv")));
        assert!(!is_unc_path(Path::new("/srv/library/movie.mkv")));
        #[cfg(windows)]
        assert!(!is_unc_path(Path::new(r"\\?\C:\library\movie.mkv")));
    }

    #[cfg(unix)]
    #[test]
    fn contained_read_rejects_outside_and_oversize_and_symlink() {
        let dir = temp_dir("contained");
        let root = dir.join("root");
        let outside = dir.join("outside.txt");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(&outside, b"secret").expect("outside write");
        std::fs::write(root.join("inside.txt"), b"hello").expect("inside write");
        assert_eq!(
            read_contained_bounded(&root, &root.join("inside.txt"), 16).expect("read inside"),
            b"hello"
        );
        assert!(matches!(
            read_contained_bounded(&root, &outside, 16),
            Err(EmbyError::Forbidden)
        ));
        assert!(matches!(
            read_contained_bounded(&root, &root.join("inside.txt"), 2),
            Err(EmbyError::BadRequest)
        ));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("link.txt")).expect("symlink");
            assert!(read_contained_bounded(&root, &root.join("link.txt"), 16).is_err());
        }
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[tokio::test]
    async fn stream_response_range_206_and_416() {
        let dir = temp_dir("range");
        let root = dir.join("root");
        std::fs::create_dir_all(&root).expect("root");
        let path = root.join("movie.mkv");
        let payload: Vec<u8> = (0..=255_u8).collect();
        std::fs::write(&path, &payload).expect("write");
        let opened = open_contained_file(&root, &path).expect("open");
        let response = build_stream_response(
            opened.file,
            opened.len,
            opened.content_type,
            Some("bytes=0-15"),
            false,
            None,
        );
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 0-15/256")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("16")
        );
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .expect("body");
        assert_eq!(body.as_ref(), &payload[..16]);

        let opened = open_contained_file(&root, &path).expect("open again");
        let response = build_stream_response(
            opened.file,
            opened.len,
            opened.content_type,
            Some("bytes=999-"),
            false,
            None,
        );
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes */256")
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn root_symlink_swap_is_rejected_for_every_contained_reader() {
        let base = temp_dir("root-symlink-swap");
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).expect("outside dir");
        std::fs::write(outside.join("movie.mkv"), b"outside secret").expect("outside file");
        let root = base.join("root");
        std::os::unix::fs::symlink(&outside, &root).expect("root symlink");
        let candidate = root.join("movie.mkv");

        assert!(matches!(
            open_contained_handle(&root, &candidate),
            Err(EmbyError::Forbidden)
        ));
        assert!(open_contained_file(&root, &candidate).is_err());
        assert!(read_contained_bounded(&root, &candidate, 1024).is_err());
        assert!(ensure_no_symlink_components(&root, &candidate).is_err());
        assert!(ensure_contained(&root, &candidate).is_err());

        // 合法根目录内的中间目录 symlink 与叶子 symlink 同样被 fd-relative 打开拒绝。
        let valid_root = base.join("valid-root");
        std::fs::create_dir_all(valid_root.join("real-dir")).expect("valid root");
        std::fs::write(valid_root.join("real-dir").join("movie.mkv"), b"inside").expect("inside");
        std::os::unix::fs::symlink(valid_root.join("real-dir"), valid_root.join("linked-dir"))
            .expect("dir symlink");
        std::os::unix::fs::symlink(
            valid_root.join("real-dir").join("movie.mkv"),
            valid_root.join("linked.mkv"),
        )
        .expect("leaf symlink");
        assert!(matches!(
            open_contained_handle(
                &valid_root,
                &valid_root.join("linked-dir").join("movie.mkv")
            ),
            Err(EmbyError::Forbidden)
        ));
        assert!(matches!(
            open_contained_handle(&valid_root, &valid_root.join("linked.mkv")),
            Err(EmbyError::Forbidden)
        ));
        assert!(read_contained_bounded(&valid_root, &valid_root.join("linked.mkv"), 1024).is_err());
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    #[tokio::test]
    async fn response_bodies_hold_the_semaphore_permit_until_dropped() {
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(1));

        let permit = semaphore.clone().try_acquire_owned().expect("permit");
        let body = permit_bytes_body(vec![1, 2, 3], permit);
        assert_eq!(semaphore.available_permits(), 0);
        drop(body);
        assert_eq_permits(&semaphore, 1);

        let base = temp_dir("permit-stream-body");
        let root = base.join("root");
        std::fs::create_dir_all(&root).expect("root");
        let path = root.join("movie.bin");
        std::fs::write(&path, vec![7_u8; 4096]).expect("media");
        let opened = open_contained_file(&root, &path).expect("open");
        let permit = semaphore.clone().try_acquire_owned().expect("permit");
        let response = build_stream_response(
            opened.file,
            opened.len,
            opened.content_type,
            None,
            false,
            Some(permit),
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            semaphore.available_permits(),
            0,
            "unread body must hold permit"
        );
        let collected = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("collect");
        assert_eq!(collected.len(), 4096);
        assert_eq!(
            semaphore.available_permits(),
            1,
            "consumed body must release permit"
        );
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    #[tokio::test]
    async fn stream_response_full_body_yields_256_kib_chunks() {
        let payload = pseudo_random_payload(600 * 1024);
        let (dir, root, path) = write_media_file("full-256k", &payload);
        let opened = open_contained_file(&root, &path).expect("open");
        let response = build_stream_response(
            opened.file,
            opened.len,
            opened.content_type,
            None,
            false,
            None,
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("614400")
        );
        let mut frames = response.into_body().into_data_stream();
        let mut chunk_sizes = Vec::new();
        let mut collected = Vec::new();
        while let Some(frame) = frames.next().await {
            let chunk = frame.expect("frame");
            chunk_sizes.push(chunk.len());
            collected.extend_from_slice(&chunk);
        }
        assert_eq!(
            chunk_sizes,
            vec![
                STREAM_BUFFER_BYTES,
                STREAM_BUFFER_BYTES,
                600 * 1024 - 2 * STREAM_BUFFER_BYTES
            ]
        );
        assert_eq!(chunk_sizes.iter().copied().max(), Some(STREAM_BUFFER_BYTES));
        assert_eq!(collected, payload);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[tokio::test]
    async fn stream_response_range_206_over_large_payload() {
        let payload = pseudo_random_payload(600 * 1024);
        let (dir, root, path) = write_media_file("range-large", &payload);
        let opened = open_contained_file(&root, &path).expect("open");
        let response = build_stream_response(
            opened.file,
            opened.len,
            opened.content_type,
            Some("bytes=1000-600000"),
            false,
            None,
        );
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 1000-600000/614400")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("599001")
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(body.as_ref(), &payload[1000..=600_000]);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[tokio::test]
    async fn permit_bytes_body_streams_256_kib_chunks_and_holds_permit() {
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let payload = pseudo_random_payload(600 * 1024);

        let permit = semaphore.clone().try_acquire_owned().expect("permit");
        let body = permit_bytes_body(payload.clone(), permit);
        assert_eq_permits(&semaphore, 0);
        let mut frames = body.into_data_stream();
        let first = frames.next().await.expect("first frame").expect("frame ok");
        assert_eq!(first.len(), STREAM_BUFFER_BYTES);
        assert_eq_permits(&semaphore, 0);
        let second = frames
            .next()
            .await
            .expect("second frame")
            .expect("frame ok");
        assert_eq!(second.len(), STREAM_BUFFER_BYTES);
        assert_eq_permits(&semaphore, 0);
        let third = frames.next().await.expect("third frame").expect("frame ok");
        assert_eq!(third.len(), 600 * 1024 - 2 * STREAM_BUFFER_BYTES);
        assert_eq_permits(&semaphore, 0);
        assert!(frames.next().await.is_none());
        assert_eq_permits(&semaphore, 1);
        let mut collected = Vec::new();
        collected.extend_from_slice(&first);
        collected.extend_from_slice(&second);
        collected.extend_from_slice(&third);
        assert_eq!(collected, payload);

        // 部分消费后丢弃响应体：许可立即释放。
        let permit = semaphore.clone().try_acquire_owned().expect("permit");
        let body = permit_bytes_body(payload.clone(), permit);
        let mut frames = body.into_data_stream();
        let first = frames.next().await.expect("first frame").expect("frame ok");
        assert_eq!(first.len(), STREAM_BUFFER_BYTES);
        assert_eq_permits(&semaphore, 0);
        drop(frames);
        assert_eq_permits(&semaphore, 1);

        // 空 Vec：未消费即释放许可；轮询直接结束且不产生任何帧。
        let permit = semaphore.clone().try_acquire_owned().expect("permit");
        let body = permit_bytes_body(Vec::new(), permit);
        assert_eq_permits(&semaphore, 0);
        drop(body);
        assert_eq_permits(&semaphore, 1);

        let permit = semaphore.clone().try_acquire_owned().expect("permit");
        let body = permit_bytes_body(Vec::new(), permit);
        let mut frames = body.into_data_stream();
        assert!(frames.next().await.is_none());
        assert_eq_permits(&semaphore, 1);
    }

    #[tokio::test]
    async fn stream_body_holds_permit_until_consumed_or_dropped() {
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let payload = pseudo_random_payload(600 * 1024);
        let (dir, root, path) = write_media_file("permit-stream-timing", &payload);

        // 完整消费：首帧后仍持有，读完后释放。
        let opened = open_contained_file(&root, &path).expect("open");
        let permit = semaphore.clone().try_acquire_owned().expect("permit");
        let response = build_stream_response(
            opened.file,
            opened.len,
            opened.content_type,
            None,
            false,
            Some(permit),
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq_permits(&semaphore, 0);
        let mut frames = response.into_body().into_data_stream();
        let first = frames.next().await.expect("first frame").expect("frame ok");
        assert_eq!(first.len(), STREAM_BUFFER_BYTES);
        assert_eq_permits(&semaphore, 0);
        let mut collected = first.to_vec();
        while let Some(frame) = frames.next().await {
            assert_eq_permits(&semaphore, 0);
            collected.extend_from_slice(&frame.expect("frame ok"));
        }
        assert_eq!(collected, payload);
        assert_eq_permits(&semaphore, 1);

        // 部分消费后丢弃：许可立即释放。
        let opened = open_contained_file(&root, &path).expect("open again");
        let permit = semaphore.clone().try_acquire_owned().expect("permit");
        let response = build_stream_response(
            opened.file,
            opened.len,
            opened.content_type,
            None,
            false,
            Some(permit),
        );
        assert_eq_permits(&semaphore, 0);
        let mut frames = response.into_body().into_data_stream();
        let first = frames.next().await.expect("first frame").expect("frame ok");
        assert_eq!(first.len(), STREAM_BUFFER_BYTES);
        assert_eq_permits(&semaphore, 0);
        drop(frames);
        assert_eq_permits(&semaphore, 1);

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[tokio::test]
    async fn stream_body_respects_remaining_bound_and_stops_at_eof() {
        let payload = pseudo_random_payload(600 * 1024);
        let (dir, root, path) = write_media_file("remaining-bound", &payload);

        // len 小于实际文件：只发送 len 字节前缀，绝不多读。
        let opened = open_contained_file(&root, &path).expect("open");
        let advertised_len = 300_000_u64;
        let response = build_stream_response(
            opened.file,
            advertised_len,
            opened.content_type,
            None,
            false,
            None,
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("300000")
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(body.len() as u64, advertised_len);
        assert_eq!(body.as_ref(), &payload[..advertised_len as usize]);

        // Range 也受同一 len 上界约束：bytes=200000- 只到 299999。
        let opened = open_contained_file(&root, &path).expect("open again");
        let response = build_stream_response(
            opened.file,
            advertised_len,
            opened.content_type,
            Some("bytes=200000-"),
            false,
            None,
        );
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 200000-299999/300000")
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("range body");
        assert_eq!(body.as_ref(), &payload[200_000..300_000]);

        // len 大于实际文件：提前 EOF 时立即结束，不产生多余帧。
        let opened = open_contained_file(&root, &path).expect("open third time");
        let response = build_stream_response(
            opened.file,
            payload.len() as u64 + 100_000,
            opened.content_type,
            None,
            false,
            None,
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("short eof body");
        assert_eq!(body.as_ref(), payload.as_slice());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    fn assert_eq_permits(semaphore: &tokio::sync::Semaphore, expected: usize) {
        assert_eq!(semaphore.available_permits(), expected);
    }

    #[test]
    fn normalize_root_strips_trailing_separators_and_keeps_bare_root() {
        let root = temp_dir("normalize");
        let with_trailing = format!("{}/", root.display());
        assert_eq!(normalize_root_path(Path::new(&with_trailing)), root);
        assert_eq!(normalize_root_path(Path::new("/")), Path::new("/"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn relative_components_rejects_dot_dotdot_empty_and_trailing_separators() {
        let root = temp_dir("relative");
        let root = normalize_root_path(&root);
        for bad in ["a/./b", "a/../b", "a//b", "a/", "a/b/", ".", "..", ""] {
            let path = root.join(bad);
            assert!(
                matches!(relative_components(&root, &path), Err(EmbyError::Forbidden)),
                "path {bad:?} must be rejected"
            );
        }
        let ok = relative_components(&root, &root.join("a").join("b.mkv")).expect("normal path");
        assert_eq!(
            ok,
            vec![
                std::ffi::OsString::from("a"),
                std::ffi::OsString::from("b.mkv")
            ]
        );
        assert!(
            matches!(relative_components(&root, &root), Err(EmbyError::Forbidden)),
            "root itself is not a file candidate"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unc_like_root_is_rejected_before_separator_normalization() {
        let result = open_contained_handle(
            Path::new("//server/share"),
            Path::new("//server/share/movie.mkv"),
        );
        assert!(
            matches!(result, Err(EmbyError::Forbidden)),
            "UNC-like root must be rejected before normalization collapses //"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_contained_handle_rejects_symlink_root_with_trailing_separator() {
        use std::os::unix::fs::symlink;

        let base = temp_dir("root-trailing");
        let real = base.join("real");
        std::fs::create_dir_all(&real).expect("real root");
        std::fs::write(real.join("movie.mkv"), b"bytes").expect("media");
        let link = base.join("link");
        symlink(&real, &link).expect("root symlink");
        let trailing_root = format!("{}/", link.display());
        let result = open_contained_handle(Path::new(&trailing_root), &link.join("movie.mkv"));
        assert!(
            matches!(result, Err(EmbyError::Forbidden)),
            "trailing separator must not allow following a symlink root"
        );
        let trailing_path = format!("{}/movie.mkv", link.display());
        let result = open_contained_handle(Path::new(&trailing_root), Path::new(&trailing_path));
        assert!(
            matches!(result, Err(EmbyError::Forbidden)),
            "trailing separator on path must not bypass root check"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
