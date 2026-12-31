//! 托管媒体目录（`OMNIPILOT_DATA_DIR/media`）下的封面与外挂字幕安全读写。
//!
//! 目录布局：
//! - `artwork/{item_id}/poster.jpg` / `fanart.jpg`
//! - `subtitles/{item_id}/{uuid}.{ext}`
//!
//! Unix 下所有写入/删除都以 `managed_media_dir` 为锚点逐段 `openat(O_NOFOLLOW)`，
//! 子目录以 `mkdirat(0700)` 创建，临时文件 `sync_all` 后 `renameat` 原子替换；
//! 非 Unix 平台采用同目录 `create_new` 临时文件 + 原子 `rename` 回退。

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
pub fn ensure_managed_dirs(managed_media_dir: &Path) -> Result<(), String> {
    for dir in [
        managed_media_dir.to_path_buf(),
        artwork_dir(managed_media_dir),
        subtitles_dir(managed_media_dir),
    ] {
        std::fs::create_dir_all(&dir)
            .map_err(|error| format!("创建托管目录失败（{:?}）", error.kind()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| format!("设置托管目录权限失败（{:?}）", error.kind()))?;
        }
    }
    Ok(())
}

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
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("创建托管目录失败（{:?}）", error.kind()))?;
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
