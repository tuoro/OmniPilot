//! 托管媒体目录（`OMNIPILOT_DATA_DIR/media`）下的封面与外挂字幕安全读写。
//!
//! 目录布局：
//! - `artwork/{item_id}/poster.jpg` / `fanart.jpg`
//! - `subtitles/{item_id}/{uuid}.{ext}`
//!
//! Unix 下所有写入/删除都以 `managed_media_dir` 为锚点逐段 `openat(O_NOFOLLOW)`，
//! 目录创建以 `mkdirat(0700)` + `fchmod` 逐段完成（绝不按路径 `create_dir_all`/`set_permissions`），
//! 临时文件 `sync_all` 后 `renameat` 原子替换；
//! 非 Unix 平台逐段 `symlink_metadata` 检查并拒绝符号链接/重解析点，采用同目录 `create_new`
//! 临时文件 + 原子 `rename` 回退。

use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

/// 单张托管图片大小上限（16 MiB）。
pub const MAX_MANAGED_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
/// 单个托管字幕大小上限（8 MiB）。
pub const MAX_MANAGED_SUBTITLE_BYTES: u64 = 8 * 1024 * 1024;

/// 托管字幕支持的扩展名白名单。
pub const MANAGED_SUBTITLE_EXTENSIONS: [&str; 5] = ["ass", "ssa", "srt", "vtt", "sup"];

/// 托管数据根目录：`{data_dir}/media`。
#[must_use]
pub fn managed_media_root(data_dir: &Path) -> PathBuf {
    data_dir.join("media")
}

/// 封面目录：`{managed_media_dir}/artwork`。
#[must_use]
pub fn artwork_dir(managed_media_dir: &Path) -> PathBuf {
    managed_media_dir.join("artwork")
}

/// 字幕目录：`{managed_media_dir}/subtitles`。
#[must_use]
pub fn subtitles_dir(managed_media_dir: &Path) -> PathBuf {
    managed_media_dir.join("subtitles")
}

/// 单个条目封面相对路径：`artwork/{item_id}/poster.jpg` 或 `fanart.jpg`。
#[must_use]
pub fn artwork_relative_path(item_id: i64, backdrop: bool) -> PathBuf {
    PathBuf::from("artwork")
        .join(item_id.to_string())
        .join(if backdrop { "fanart.jpg" } else { "poster.jpg" })
}

/// 单个条目封面绝对路径。
#[must_use]
pub fn artwork_path(managed_media_dir: &Path, item_id: i64, backdrop: bool) -> PathBuf {
    managed_media_dir.join(artwork_relative_path(item_id, backdrop))
}

/// 单个条目字幕目录相对路径：`subtitles/{item_id}`。
#[must_use]
pub fn subtitle_item_relative_dir(item_id: i64) -> PathBuf {
    PathBuf::from("subtitles").join(item_id.to_string())
}

/// 单个条目字幕绝对目录。
#[must_use]
pub fn subtitle_item_dir(managed_media_dir: &Path, item_id: i64) -> PathBuf {
    managed_media_dir.join(subtitle_item_relative_dir(item_id))
}

/// 托管字幕相对路径：`subtitles/{item_id}/{stored_name}`。
#[must_use]
pub fn subtitle_relative_path(item_id: i64, stored_name: &str) -> PathBuf {
    subtitle_item_relative_dir(item_id).join(stored_name)
}

/// 托管字幕绝对路径。
#[must_use]
pub fn subtitle_path(managed_media_dir: &Path, item_id: i64, stored_name: &str) -> PathBuf {
    managed_media_dir.join(subtitle_relative_path(item_id, stored_name))
}

/// 校验托管存储文件名：仅允许 `{uuid}.{ext}` 形式的单个普通文件名，绝不含路径分隔符、
/// `..`、NUL 或控制字符。
#[must_use]
pub fn validate_stored_name(stored_name: &str) -> bool {
    if stored_name.is_empty() || stored_name.len() > 128 {
        return false;
    }
    if stored_name == "." || stored_name == ".." || stored_name.contains("..") {
        return false;
    }
    stored_name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// 校验扩展名是否在字幕白名单内并返回规范化小写格式。
#[must_use]
pub fn normalize_subtitle_extension(extension: &str) -> Option<&'static str> {
    let lower = extension.trim_start_matches('.').to_ascii_lowercase();
    MANAGED_SUBTITLE_EXTENSIONS
        .iter()
        .find(|candidate| **candidate == lower)
        .copied()
}

/// 判断某个本地路径是否落在 `{managed_media_dir}/artwork/` 下（仅词法判断）。
#[must_use]
pub fn is_managed_artwork_path(managed_media_dir: &Path, path: &str) -> bool {
    let artwork = artwork_dir(managed_media_dir);
    let candidate = Path::new(path);
    candidate.starts_with(&artwork)
        && candidate.components().all(|component| {
            matches!(
                component,
                Component::Normal(_) | Component::RootDir | Component::Prefix(_)
            )
        })
}

/// 判断某个路径是否落在 `{managed_media_dir}/subtitles/{item_id}/` 下（仅词法判断）。
#[must_use]
pub fn is_managed_subtitle_path(managed_media_dir: &Path, item_id: i64, path: &Path) -> bool {
    let dir = subtitle_item_dir(managed_media_dir, item_id);
    path.starts_with(&dir)
        && path.components().all(|component| {
            matches!(
                component,
                Component::Normal(_) | Component::RootDir | Component::Prefix(_)
            )
        })
}

/// 确保托管目录存在并收紧权限为 `0700`（Unix）。
///
/// Unix 下从最深的已存在祖先开始逐段 `mkdirat` + `openat(O_DIRECTORY | O_NOFOLLOW)`，
/// 权限只通过已打开目录 fd 的 `fchmod` 收紧，绝不按路径 `create_dir_all`/`set_permissions`
/// （避免 `managed_media_dir`/`artwork`/`subtitles` 处的 symlink 让 chmod 落到根目录外）。
/// 既有祖先先 `canonicalize` 以解析系统级路径别名（如 macOS `/var` → `/private/var`）；
/// 从最深的已存在组件向下的每一段都不跟随链接，其中任何一段是 symlink 都会返回错误。
/// 非 Unix 平台逐段 `symlink_metadata` 检查并拒绝符号链接/重解析点。
pub fn ensure_managed_dirs(managed_media_dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        ensure_managed_dirs_unix(managed_media_dir)
    }
    #[cfg(not(unix))]
    {
        ensure_managed_dirs_fallback(managed_media_dir)
    }
}

#[cfg(unix)]
fn ensure_managed_dirs_unix(managed_media_dir: &Path) -> Result<(), String> {
    use std::ffi::{CString, OsString};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::OwnedFd;

    use rustix::fs::{Mode, OFlags, fchmod, mkdirat, openat};

    fn map_errno(error: rustix::io::Errno, label: &str) -> String {
        format!("{label}失败（{:?}）", std::io::Error::from(error).kind())
    }

    // 词法归一化（不解析 symlink）：`..` 直接消去，避免 `mkdirat("..")` 之类的越界段。
    let absolute = std::path::absolute(managed_media_dir)
        .map_err(|error| format!("解析托管根目录失败（{:?}）", error.kind()))?;
    let mut components: Vec<OsString> = Vec::new();
    for component in absolute.components() {
        match component {
            Component::RootDir => components.clear(),
            Component::Normal(name) => components.push(name.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if components.pop().is_none() {
                    return Err("托管根目录路径非法".to_owned());
                }
            }
            Component::Prefix(_) => return Err("托管根目录路径非法".to_owned()),
        }
    }
    if components.is_empty() {
        return Err("托管根目录不能为文件系统根".to_owned());
    }
    let build_path = |count: usize| -> PathBuf {
        let mut path = PathBuf::from("/");
        for name in &components[..count] {
            path.push(name);
        }
        path
    };
    // 找最深的已存在祖先（`symlink_metadata` 不跟随最终组件）：它自身是 symlink 时直接拒绝。
    let mut anchor_len = components.len();
    loop {
        match std::fs::symlink_metadata(build_path(anchor_len)) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err("托管根目录路径包含符号链接，拒绝跟随".to_owned());
                }
                if !metadata.is_dir() {
                    return Err("托管根目录路径的既有组件不是目录".to_owned());
                }
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if anchor_len == 0 {
                    return Err("托管根目录路径不存在".to_owned());
                }
                anchor_len -= 1;
            }
            Err(error) => return Err(format!("检查托管根目录失败（{:?}）", error.kind())),
        }
    }
    // 仅既有祖先按系统语义解析（如 /var → /private/var）；其后的每一段都 O_NOFOLLOW。
    let canonical_anchor = std::fs::canonicalize(build_path(anchor_len))
        .map_err(|error| format!("解析托管根目录祖先失败（{:?}）", error.kind()))?;
    let anchor_c = CString::new(canonical_anchor.as_os_str().as_bytes())
        .map_err(|_| "托管根目录包含非法 NUL 字节".to_owned())?;
    let mut dir_fd: OwnedFd = openat(
        rustix::fs::CWD,
        anchor_c.as_c_str(),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| map_errno(error, "打开托管根目录祖先"))?;
    for name in &components[anchor_len..] {
        let name_c =
            CString::new(name.as_bytes()).map_err(|_| "托管根目录包含非法 NUL 字节".to_owned())?;
        match mkdirat(&dir_fd, name_c.as_c_str(), Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(map_errno(error, "创建托管根目录")),
        }
        let next = openat(
            &dir_fd,
            name_c.as_c_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| map_errno(error, "打开托管根目录"))?;
        dir_fd = next;
    }
    // dir_fd 即 managed_media_dir：以 fd 为准收紧权限，绝不按路径 chmod。
    fchmod(&dir_fd, Mode::from_raw_mode(0o700))
        .map_err(|error| map_errno(error, "设置托管根目录权限"))?;
    for category in ["artwork", "subtitles"] {
        match mkdirat(&dir_fd, category, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(map_errno(error, "创建托管子目录")),
        }
        let category_fd = openat(
            &dir_fd,
            category,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| map_errno(error, "打开托管子目录"))?;
        fchmod(&category_fd, Mode::from_raw_mode(0o700))
            .map_err(|error| map_errno(error, "设置托管子目录权限"))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_managed_dirs_fallback(managed_media_dir: &Path) -> Result<(), String> {
    for dir in [
        managed_media_dir.to_path_buf(),
        artwork_dir(managed_media_dir),
        subtitles_dir(managed_media_dir),
    ] {
        ensure_dir_no_links(&dir)?;
    }
    Ok(())
}

/// 非 Unix 回退：逐段 `symlink_metadata` 检查并创建，拒绝符号链接/重解析点。
#[cfg(not(unix))]
fn ensure_dir_no_links(path: &Path) -> Result<(), String> {
    let absolute = std::path::absolute(path)
        .map_err(|error| format!("解析托管目录失败（{:?}）", error.kind()))?;
    let mut current = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => return Err("托管目录路径不能包含 ..".to_owned()),
            Component::Normal(name) => {
                current.push(name);
                match std::fs::symlink_metadata(&current) {
                    Ok(metadata) => {
                        if is_link_or_reparse_point(&metadata) {
                            return Err("托管目录路径包含符号链接/重解析点，拒绝跟随".to_owned());
                        }
                        if !metadata.is_dir() {
                            return Err("托管目录路径的既有组件不是目录".to_owned());
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        std::fs::create_dir(&current)
                            .map_err(|error| format!("创建托管目录失败（{:?}）", error.kind()))?;
                    }
                    Err(error) => return Err(format!("检查托管目录失败（{:?}）", error.kind())),
                }
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_link_or_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_type().is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(any(unix, windows)))]
fn is_link_or_reparse_point(metadata: &std::fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

#[cfg(unix)]
fn validate_relative(relative: &Path) -> Result<Vec<std::ffi::CString>, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    let mut names = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let bytes = part.as_bytes();
                if bytes.is_empty() || bytes == b"." || bytes == b".." {
                    return Err("托管路径包含非法路径段".to_owned());
                }
                names
                    .push(CString::new(bytes).map_err(|_| "托管路径包含非法 NUL 字节".to_owned())?);
            }
            _ => return Err("托管路径必须为相对路径且不含 ..".to_owned()),
        }
    }
    if names.is_empty() {
        return Err("托管路径为空".to_owned());
    }
    Ok(names)
}

/// 以 `managed_media_dir` 为锚点原子写入文件（自动创建 0700 子目录）。
pub fn write_managed_file(
    managed_media_dir: &Path,
    relative: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    ensure_managed_dirs(managed_media_dir)?;
    #[cfg(unix)]
    {
        write_managed_file_unix(managed_media_dir, relative, bytes)
    }
    #[cfg(not(unix))]
    {
        write_managed_file_fallback(managed_media_dir, relative, bytes)
    }
}

#[cfg(unix)]
fn write_managed_file_unix(
    managed_media_dir: &Path,
    relative: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::OwnedFd;

    use rustix::fs::{Mode, OFlags, mkdirat, openat, renameat, unlinkat};

    fn map_errno(error: rustix::io::Errno, label: &str) -> String {
        format!("{label}失败（{:?}）", std::io::Error::from(error).kind())
    }

    let names = validate_relative(relative)?;
    let root_c = CString::new(managed_media_dir.as_os_str().as_bytes())
        .map_err(|_| "托管根目录包含非法 NUL 字节".to_owned())?;
    let mut dir_fd: OwnedFd = openat(
        rustix::fs::CWD,
        root_c.as_c_str(),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| map_errno(error, "打开托管根目录"))?;
    let (final_name, parent_names) = names
        .split_last()
        .ok_or_else(|| "托管路径为空".to_owned())?;
    for name in parent_names {
        match mkdirat(&dir_fd, name.as_c_str(), Mode::from_raw_mode(0o700)) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(map_errno(error, "创建托管子目录")),
        }
        let next = openat(
            &dir_fd,
            name.as_c_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| map_errno(error, "打开托管子目录"))?;
        dir_fd = next;
    }

    let mut random = [0_u8; 8];
    let _ = getrandom::fill(&mut random);
    let mut temp_name = String::from(".omnipilot-tmp-");
    for byte in random {
        use std::fmt::Write as _;
        let _ = write!(temp_name, "{byte:02x}");
    }
    let temp_c = CString::new(temp_name.as_bytes()).map_err(|_| "临时文件名非法".to_owned())?;
    let create_flags =
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let temp_fd = openat(
        &dir_fd,
        temp_c.as_c_str(),
        create_flags,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|error| map_errno(error, "创建托管临时文件"))?;
    let mut temp_file = std::fs::File::from(temp_fd);
    if let Err(error) = temp_file.write_all(bytes) {
        drop(temp_file);
        let _ = unlinkat(&dir_fd, temp_c.as_c_str(), rustix::fs::AtFlags::empty());
        return Err(format!("写入托管临时文件失败（{:?}）", error.kind()));
    }
    if let Err(error) = temp_file.sync_all() {
        drop(temp_file);
        let _ = unlinkat(&dir_fd, temp_c.as_c_str(), rustix::fs::AtFlags::empty());
        return Err(format!("同步托管临时文件失败（{:?}）", error.kind()));
    }
    drop(temp_file);
    if let Err(error) = renameat(&dir_fd, temp_c.as_c_str(), &dir_fd, final_name.as_c_str()) {
        let _ = unlinkat(&dir_fd, temp_c.as_c_str(), rustix::fs::AtFlags::empty());
        return Err(map_errno(error, "替换托管目标文件"));
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_managed_file_fallback(
    managed_media_dir: &Path,
    relative: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err("托管路径必须为相对路径且不含 ..".to_owned());
        }
    }
    let target = managed_media_dir.join(relative);
    let parent = target.parent().ok_or_else(|| "托管路径为空".to_owned())?;
    ensure_dir_no_links(parent)?;
    if let Ok(metadata) = std::fs::symlink_metadata(&target) {
        if is_link_or_reparse_point(&metadata) {
            return Err("托管目标路径是符号链接/重解析点，拒绝写入".to_owned());
        }
    }
    let mut random = [0_u8; 8];
    let _ = getrandom::fill(&mut random);
    let mut_name = format!(".omnipilot-tmp-{}", u64::from_le_bytes(random));
    let temp = parent.join(mut_name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|error| format!("创建托管临时文件失败（{:?}）", error.kind()))?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&temp);
        return Err(format!("写入托管临时文件失败（{:?}）", error.kind()));
    }
    drop(file);
    if let Err(error) = std::fs::rename(&temp, &target) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("替换托管目标文件失败（{:?}）", error.kind()));
    }
    Ok(())
}

/// 以 `managed_media_dir` 为锚点安全删除文件（fd-relative `unlinkat`）。
///
/// 返回 `Ok(false)` 表示文件已不存在。
pub fn remove_managed_file(managed_media_dir: &Path, relative: &Path) -> Result<bool, String> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::io::OwnedFd;

        use rustix::fs::{AtFlags, Mode, OFlags, openat, unlinkat};

        let names = validate_relative(relative)?;
        let root_c = CString::new(managed_media_dir.as_os_str().as_bytes())
            .map_err(|_| "托管根目录包含非法 NUL 字节".to_owned())?;
        let mut dir_fd: OwnedFd = match openat(
            rustix::fs::CWD,
            root_c.as_c_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(false),
            Err(error) => {
                return Err(format!(
                    "打开托管根目录失败（{:?}）",
                    std::io::Error::from(error).kind()
                ));
            }
        };
        let (final_name, parent_names) = names
            .split_last()
            .ok_or_else(|| "托管路径为空".to_owned())?;
        for name in parent_names {
            let next = match openat(
                &dir_fd,
                name.as_c_str(),
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::NOENT) => return Ok(false),
                Err(error) => {
                    return Err(format!(
                        "打开托管子目录失败（{:?}）",
                        std::io::Error::from(error).kind()
                    ));
                }
            };
            dir_fd = next;
        }
        match unlinkat(&dir_fd, final_name.as_c_str(), AtFlags::empty()) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(format!(
                "删除托管文件失败（{:?}）",
                std::io::Error::from(error).kind()
            )),
        }
    }
    #[cfg(not(unix))]
    {
        for component in relative.components() {
            if !matches!(component, Component::Normal(_)) {
                return Err("托管路径必须为相对路径且不含 ..".to_owned());
            }
        }
        match std::fs::remove_file(managed_media_dir.join(relative)) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!("删除托管文件失败（{:?}）", error.kind())),
        }
    }
}

/// 尽力安全删除某个条目的托管封面目录与字幕目录：
/// `{managed_media_dir}/artwork/{item_id}/` 与 `{managed_media_dir}/subtitles/{item_id}/`。
///
/// - 目录不存在返回 `Ok(())`；
/// - Unix 下从 `managed_media_dir` 起逐段 `openat(O_DIRECTORY | O_NOFOLLOW)`，递归删除时
///   对普通文件/子目录只删除目录项本身（`unlinkat`），绝不跟随 symlink；条目目录本身是
///   symlink 时拒绝并返回错误；
/// - 非 Unix 下逐段 `symlink_metadata` 检查，遇到符号链接/重解析点即拒绝（返回错误）。
///
/// 两个分类目录都会尝试处理（best-effort），返回遇到的第一个错误。
pub fn remove_managed_item_dirs(managed_media_dir: &Path, item_id: i64) -> Result<(), String> {
    #[cfg(unix)]
    {
        remove_managed_item_dirs_unix(managed_media_dir, item_id)
    }
    #[cfg(not(unix))]
    {
        remove_managed_item_dirs_fallback(managed_media_dir, item_id)
    }
}

#[cfg(unix)]
fn remove_managed_item_dirs_unix(managed_media_dir: &Path, item_id: i64) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::OwnedFd;

    use rustix::fs::{AtFlags, Dir, Mode, OFlags, openat, unlinkat};

    fn map_errno(error: rustix::io::Errno, label: &str) -> String {
        format!("{label}失败（{:?}）", std::io::Error::from(error).kind())
    }

    // 清空已打开的条目目录（fd-relative）：子目录递归进入，symlink/普通文件只 unlink 目录项。
    fn remove_contents(dir_fd: &OwnedFd) -> Result<(), String> {
        let mut names = Vec::new();
        let dir = Dir::read_from(dir_fd).map_err(|error| map_errno(error, "读取托管条目目录"))?;
        for entry in dir {
            let entry = entry.map_err(|error| map_errno(error, "读取托管条目目录"))?;
            let name = entry.file_name();
            if name.to_bytes() == b"." || name.to_bytes() == b".." {
                continue;
            }
            names.push(name.to_owned());
        }
        for name in names {
            match openat(
                dir_fd,
                name.as_c_str(),
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(child) => {
                    let cleared = remove_contents(&child);
                    drop(child);
                    cleared?;
                    match unlinkat(dir_fd, name.as_c_str(), AtFlags::REMOVEDIR) {
                        Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                        Err(error) => return Err(map_errno(error, "删除托管子目录")),
                    }
                }
                Err(rustix::io::Errno::NOENT) => {}
                Err(rustix::io::Errno::LOOP) | Err(rustix::io::Errno::NOTDIR) => {
                    // symlink 或普通文件：只删除目录项本身，绝不跟随。
                    match unlinkat(dir_fd, name.as_c_str(), AtFlags::empty()) {
                        Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                        Err(error) => return Err(map_errno(error, "删除托管条目文件")),
                    }
                }
                Err(error) => return Err(map_errno(error, "打开托管条目子目录")),
            }
        }
        Ok(())
    }

    fn remove_item_dir(category_fd: &OwnedFd, item_name: &CString) -> Result<(), String> {
        match openat(
            category_fd,
            item_name.as_c_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(item_fd) => {
                let cleared = remove_contents(&item_fd);
                drop(item_fd);
                cleared?;
                match unlinkat(category_fd, item_name.as_c_str(), AtFlags::REMOVEDIR) {
                    Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
                    Err(error) => Err(map_errno(error, "删除托管条目目录")),
                }
            }
            Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(rustix::io::Errno::LOOP) | Err(rustix::io::Errno::NOTDIR) => {
                Err("托管条目目录是符号链接或非目录，拒绝删除".to_owned())
            }
            Err(error) => Err(map_errno(error, "打开托管条目目录")),
        }
    }

    let root_c = CString::new(managed_media_dir.as_os_str().as_bytes())
        .map_err(|_| "托管根目录包含非法 NUL 字节".to_owned())?;
    let root_fd = match openat(
        rustix::fs::CWD,
        root_c.as_c_str(),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(()),
        Err(error) => return Err(map_errno(error, "打开托管根目录")),
    };
    let item_name = CString::new(item_id.to_string()).map_err(|_| "条目 ID 非法".to_owned())?;
    let mut first_error: Option<String> = None;
    for category in ["artwork", "subtitles"] {
        match openat(
            &root_fd,
            category,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(category_fd) => {
                if let Err(error) = remove_item_dir(&category_fd, &item_name) {
                    first_error.get_or_insert(error);
                }
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(error) => {
                first_error.get_or_insert(map_errno(error, "打开托管分类目录"));
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
fn remove_managed_item_dirs_fallback(managed_media_dir: &Path, item_id: i64) -> Result<(), String> {
    fn remove_tree(dir: &Path) -> Result<(), String> {
        let entries = std::fs::read_dir(dir)
            .map_err(|error| format!("读取托管条目目录失败（{:?}）", error.kind()))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| format!("读取托管条目目录失败（{:?}）", error.kind()))?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)
                .map_err(|error| format!("检查托管条目失败（{:?}）", error.kind()))?;
            if is_link_or_reparse_point(&metadata) {
                return Err("托管条目目录包含符号链接/重解析点，拒绝删除".to_owned());
            }
            if metadata.is_dir() {
                remove_tree(&path)?;
            } else {
                std::fs::remove_file(&path)
                    .map_err(|error| format!("删除托管条目文件失败（{:?}）", error.kind()))?;
            }
        }
        std::fs::remove_dir(dir)
            .map_err(|error| format!("删除托管条目目录失败（{:?}）", error.kind()))
    }

    // 逐段检查到 `path`：任何组件是链接/重解析点 → Err；遇到不存在的组件 → Ok(false)。
    fn checked_existing_dir(path: &Path) -> Result<bool, String> {
        let absolute = std::path::absolute(path)
            .map_err(|error| format!("解析托管目录失败（{:?}）", error.kind()))?;
        let mut current = PathBuf::new();
        for component in absolute.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => current.push(component.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => return Err("托管目录路径不能包含 ..".to_owned()),
                Component::Normal(name) => {
                    current.push(name);
                    match std::fs::symlink_metadata(&current) {
                        Ok(metadata) => {
                            if is_link_or_reparse_point(&metadata) {
                                return Err(
                                    "托管目录路径包含符号链接/重解析点，拒绝跟随".to_owned()
                                );
                            }
                            if !metadata.is_dir() {
                                return Err("托管目录路径的既有组件不是目录".to_owned());
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            return Ok(false);
                        }
                        Err(error) => {
                            return Err(format!("检查托管目录失败（{:?}）", error.kind()));
                        }
                    }
                }
            }
        }
        Ok(true)
    }

    let mut first_error: Option<String> = None;
    for category in ["artwork", "subtitles"] {
        let category_dir = managed_media_dir.join(category);
        match checked_existing_dir(&category_dir) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(error) => {
                first_error.get_or_insert(error);
                continue;
            }
        }
        let item_dir = category_dir.join(item_id.to_string());
        match checked_existing_dir(&item_dir) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(error) => {
                first_error.get_or_insert(error);
                continue;
            }
        }
        if let Err(error) = remove_tree(&item_dir) {
            first_error.get_or_insert(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// 有界读取托管目录内文件（fd-relative containment，拒绝 symlink 与超限文件）。
pub fn read_managed_file(
    managed_media_dir: &Path,
    relative: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, crate::EmbyError> {
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(crate::EmbyError::BadRequest);
        }
    }
    crate::stream::read_contained_bounded(
        managed_media_dir,
        &managed_media_dir.join(relative),
        max_bytes,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "omni-emby-managed-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(&dir).expect("temp dir is created");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .expect("path metadata")
            .permissions()
            .mode()
            & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn ensure_managed_dirs_creates_missing_root_and_tightens_via_fds() {
        let temp = TempDir::new("ensure-creates");
        let media = temp.path().join("data/nested/media");
        ensure_managed_dirs(&media).expect("managed dirs create");
        for dir in [&media, &media.join("artwork"), &media.join("subtitles")] {
            assert_eq!(mode_of(dir), 0o700, "{dir:?} must be 0700");
        }
        assert!(temp.path().join("data/nested").is_dir());
        // 幂等：重复调用不报错、权限保持 0700。
        ensure_managed_dirs(&media).expect("managed dirs idempotent");
        assert_eq!(mode_of(&media), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_managed_dirs_rejects_symlinked_root_without_chmodding_target() {
        let temp = TempDir::new("ensure-root-link");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("outside dir");
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755))
            .expect("outside mode");
        let media = temp.path().join("media");
        std::os::unix::fs::symlink(&outside, &media).expect("root symlink");

        let error = ensure_managed_dirs(&media).expect_err("symlinked root must be rejected");
        assert!(!error.is_empty());
        assert_eq!(
            mode_of(&outside),
            0o755,
            "outside target must not be chmodded"
        );
        assert!(!outside.join("artwork").exists());
        assert!(!outside.join("subtitles").exists());
        assert!(
            std::fs::symlink_metadata(&media)
                .expect("link remains")
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_managed_dirs_rejects_symlinked_category_without_chmodding_target() {
        for category in ["artwork", "subtitles"] {
            let temp = TempDir::new("ensure-category-link");
            let media = temp.path().join("media");
            ensure_managed_dirs(&media).expect("managed dirs create");
            let outside = temp.path().join("outside");
            std::fs::create_dir_all(&outside).expect("outside dir");
            std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755))
                .expect("outside mode");
            std::fs::remove_dir(media.join(category)).expect("remove real category dir");
            std::os::unix::fs::symlink(&outside, media.join(category)).expect("category symlink");

            let error =
                ensure_managed_dirs(&media).expect_err("symlinked category must be rejected");
            assert!(!error.is_empty(), "category {category}");
            assert_eq!(
                mode_of(&outside),
                0o755,
                "outside target of {category} must not be chmodded"
            );
            assert!(!outside.join("poster.jpg").exists());
            assert!(
                std::fs::symlink_metadata(media.join(category))
                    .expect("link remains")
                    .file_type()
                    .is_symlink()
            );
        }
    }

    #[test]
    fn ensure_managed_dirs_rejects_non_directory_root() {
        let temp = TempDir::new("ensure-file");
        let media = temp.path().join("media");
        std::fs::write(&media, b"not a dir").expect("file writes");
        assert!(ensure_managed_dirs(&media).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn remove_managed_item_dirs_cleans_trees_without_following_symlinks() {
        let temp = TempDir::new("remove");
        let media = temp.path().join("media");
        ensure_managed_dirs(&media).expect("managed dirs create");
        let artwork = media.join("artwork/7");
        let subtitles = media.join("subtitles/7");
        std::fs::create_dir_all(artwork.join("nested/deep")).expect("artwork tree");
        std::fs::write(artwork.join("poster.jpg"), b"poster").expect("poster");
        std::fs::write(artwork.join("nested/deep/fanart.jpg"), b"fanart").expect("fanart");
        std::fs::create_dir_all(&subtitles).expect("subtitle dir");
        std::fs::write(subtitles.join("abc.srt"), b"sub").expect("subtitle");
        // 其他条目的目录必须保留。
        std::fs::create_dir_all(media.join("artwork/8")).expect("other item dir");
        std::fs::write(media.join("artwork/8/poster.jpg"), b"other").expect("other poster");
        // 根目录外的“受害者”内容：通过 symlink 指进去，删除时绝不能触碰。
        let victim = temp.path().join("victim");
        std::fs::create_dir_all(&victim).expect("victim dir");
        std::fs::write(victim.join("keep.txt"), b"keep").expect("victim file");
        std::os::unix::fs::symlink(&victim, artwork.join("escape-dir")).expect("dir symlink");
        std::os::unix::fs::symlink(victim.join("keep.txt"), artwork.join("escape-file"))
            .expect("file symlink");

        remove_managed_item_dirs(&media, 7).expect("remove item dirs");
        assert!(!artwork.exists(), "artwork item dir removed");
        assert!(!subtitles.exists(), "subtitle item dir removed");
        assert!(media.join("artwork/8/poster.jpg").is_file());
        assert_eq!(
            std::fs::read(victim.join("keep.txt")).expect("victim intact"),
            b"keep"
        );
        assert!(victim.is_dir(), "symlink target dir untouched");

        // 不存在返回 Ok。
        remove_managed_item_dirs(&media, 999).expect("missing item is ok");
        remove_managed_item_dirs(&temp.path().join("absent"), 7).expect("missing root is ok");
    }

    #[cfg(unix)]
    #[test]
    fn remove_managed_item_dirs_refuses_symlinked_item_dir_without_touching_target() {
        let temp = TempDir::new("remove-link");
        let media = temp.path().join("media");
        ensure_managed_dirs(&media).expect("managed dirs create");
        let victim = temp.path().join("victim");
        std::fs::create_dir_all(&victim).expect("victim dir");
        std::fs::write(victim.join("keep.txt"), b"keep").expect("victim file");
        std::os::unix::fs::symlink(&victim, media.join("artwork/9")).expect("item symlink");
        // 另一个分类目录是真实目录：best-effort 仍应清理它。
        std::fs::create_dir_all(media.join("subtitles/9")).expect("subtitle dir");
        std::fs::write(media.join("subtitles/9/x.srt"), b"sub").expect("subtitle file");

        let error = remove_managed_item_dirs(&media, 9).expect_err("symlinked item dir refused");
        assert!(!error.is_empty());
        assert_eq!(
            std::fs::read(victim.join("keep.txt")).expect("victim intact"),
            b"keep"
        );
        assert!(victim.is_dir());
        assert!(
            std::fs::symlink_metadata(media.join("artwork/9"))
                .expect("link remains")
                .file_type()
                .is_symlink()
        );
        assert!(
            !media.join("subtitles/9").exists(),
            "other category still cleaned best-effort"
        );
    }

    #[test]
    fn read_managed_file_enforces_byte_limit() {
        let temp = TempDir::new("read");
        let media = temp.path().join("media");
        let relative = Path::new("artwork/5/poster.jpg");
        write_managed_file(&media, relative, b"12345678").expect("write managed");
        assert_eq!(
            read_managed_file(&media, relative, 8).expect("exact limit accepted"),
            b"12345678"
        );
        assert!(
            read_managed_file(&media, relative, 7).is_err(),
            "file over the byte limit must be rejected"
        );
        assert!(read_managed_file(&media, Path::new("artwork/5/missing.jpg"), 8).is_err());
        assert!(read_managed_file(&media, Path::new("../escape"), 8).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn read_managed_file_rejects_symlinks_inside_managed_root() {
        let temp = TempDir::new("read-link");
        let media = temp.path().join("media");
        ensure_managed_dirs(&media).expect("managed dirs create");
        let outside = temp.path().join("outside.txt");
        std::fs::write(&outside, b"secret").expect("outside file");
        std::os::unix::fs::symlink(&outside, media.join("artwork/secret.txt")).expect("symlink");
        assert!(read_managed_file(&media, Path::new("artwork/secret.txt"), 1024).is_err());
    }
}
