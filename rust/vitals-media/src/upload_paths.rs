//! Safe resolution of uploaded file keys and the shared static directory.
//!
//! `file_key` values come from the database, imports, and request bodies.
//! Every filesystem touch of an upload goes through [`resolve_upload_path`]:
//! the key must be a plain relative path (no `..`, no absolute/root/Windows
//! drive prefixes, no backslashes, no NUL), and the resolved path must stay
//! inside the canonical base directory after following existing components.

use std::fmt;
use std::path::{Component, Path, PathBuf};

pub const STATIC_DIR_ENV_PRIMARY: &str = "VITALS_WEB_STATIC_DIR";
pub const STATIC_DIR_ENV_LEGACY: &str = "VITALS_STATIC_DIR";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadPathError {
    EmptyKey,
    InvalidKey(String),
    Symlink(String),
    OutsideRoot,
    Io(String),
}

impl fmt::Display for UploadPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UploadPathError::EmptyKey => write!(f, "upload file key is empty"),
            UploadPathError::InvalidKey(key) => write!(f, "invalid upload file key: {key}"),
            UploadPathError::Symlink(key) => {
                write!(f, "upload path contains a symlink: {key}")
            }
            UploadPathError::OutsideRoot => write!(f, "upload path escapes the uploads root"),
            UploadPathError::Io(message) => write!(f, "upload path error: {message}"),
        }
    }
}

impl std::error::Error for UploadPathError {}

/// Resolve the static root from explicit env values, preferring
/// `VITALS_WEB_STATIC_DIR` and accepting the legacy `VITALS_STATIC_DIR` when the
/// primary is unset/blank. Falls back to the repository `web/static` path.
pub fn static_dir_from_vars(primary: Option<&str>, legacy: Option<&str>) -> PathBuf {
    for value in [primary, legacy].into_iter().flatten() {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/static")
}

/// Static root from the process environment (web static dir first).
pub fn static_dir_from_env() -> PathBuf {
    let primary = std::env::var(STATIC_DIR_ENV_PRIMARY).ok();
    let legacy = std::env::var(STATIC_DIR_ENV_LEGACY).ok();
    static_dir_from_vars(primary.as_deref(), legacy.as_deref())
}

/// Validate a relative `file_key` lexically and return its normalized relative
/// path. Rejects traversal, absolute paths, Windows prefixes/backslashes,
/// colons (drive/ADS), NUL bytes, empty/dot components, and leading/trailing
/// slashes.
pub fn validate_relative_key(key: &str) -> Result<PathBuf, UploadPathError> {
    if key.is_empty() {
        return Err(UploadPathError::EmptyKey);
    }
    if key.contains('\\') || key.contains('\0') || key.contains(':') {
        return Err(UploadPathError::InvalidKey(key.to_string()));
    }
    if key.starts_with('/') || key.ends_with('/') {
        return Err(UploadPathError::InvalidKey(key.to_string()));
    }
    let mut out = PathBuf::new();
    for segment in key.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(UploadPathError::InvalidKey(key.to_string()));
        }
        let mut components = Path::new(segment).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(part)), None) if !part.is_empty() => out.push(part),
            _ => return Err(UploadPathError::InvalidKey(key.to_string())),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(UploadPathError::EmptyKey);
    }
    Ok(out)
}

/// Resolve `base/key` to a canonical path guaranteed to stay inside `base`.
///
/// The target itself may not exist yet (deletes of already-missing files,
/// writing a new derivative): every existing ancestor component is checked
/// (symlinks are rejected, canonical paths must remain under the canonical
/// base), and the remaining normal components are appended lexically.
pub fn resolve_upload_path(base: &Path, key: &str) -> Result<PathBuf, UploadPathError> {
    let rel = validate_relative_key(key)?;
    let base_canon = std::fs::canonicalize(base)
        .map_err(|e| UploadPathError::Io(format!("{}: {e}", base.display())))?;
    let components: Vec<std::ffi::OsString> = rel
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_os_string()),
            _ => None,
        })
        .collect();
    if components.is_empty() {
        return Err(UploadPathError::EmptyKey);
    }
    let mut current = base_canon.clone();
    for (index, part) in components.iter().enumerate() {
        let next = current.join(part);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(UploadPathError::Symlink(key.to_string()));
                }
                let canon = std::fs::canonicalize(&next)
                    .map_err(|e| UploadPathError::Io(format!("{}: {e}", next.display())))?;
                if !canon.starts_with(&base_canon) {
                    return Err(UploadPathError::OutsideRoot);
                }
                current = canon;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                for rest in &components[index..] {
                    current.push(rest);
                }
                if !current.starts_with(&base_canon) {
                    return Err(UploadPathError::OutsideRoot);
                }
                return Ok(current);
            }
            Err(e) => {
                return Err(UploadPathError::Io(format!("{}: {e}", next.display())));
            }
        }
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_base(tag: &str) -> PathBuf {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vitals-media-paths-{}-{tag}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp base");
        dir
    }

    #[test]
    fn resolves_legitimate_nested_keys() {
        let base = temp_base("nested");
        std::fs::create_dir_all(base.join("progress_photos/2026")).expect("dirs");
        let key = "progress_photos/2026/ab12.jpeg";
        std::fs::write(base.join(key), b"img").expect("write");
        let resolved = resolve_upload_path(&base, key).expect("resolve");
        assert!(resolved.is_file());
        assert!(resolved.ends_with("progress_photos/2026/ab12.jpeg"));

        // Non-existing nested target (write/delete path) still resolves inside.
        let missing = resolve_upload_path(&base, "progress_photos/2027/new.png").expect("missing");
        assert!(missing.starts_with(std::fs::canonicalize(&base).unwrap()));
        assert!(missing.ends_with("progress_photos/2027/new.png"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_traversal_absolute_and_windows_forms() {
        let base = temp_base("reject");
        for key in [
            "../secret.txt",
            "a/../../b",
            "a/..",
            "..",
            "/etc/passwd",
            "C:/Windows/win.ini",
            "C:\\Windows\\win.ini",
            "..\\secret.txt",
            "a\\..\\b",
            "a//b",
            "a/./b",
            "./a",
            "a/",
            "",
        ] {
            let result = resolve_upload_path(&base, key);
            assert!(result.is_err(), "key should be rejected: {key:?}");
        }
        assert!(matches!(
            validate_relative_key("progress_photos/2026_x/a.jpg").unwrap().to_string_lossy(),
            ref s if s.contains("progress_photos")
        ));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn static_dir_prefers_web_env_and_falls_back_to_legacy() {
        assert_eq!(
            static_dir_from_vars(Some("/app/web/static"), Some("/legacy")),
            PathBuf::from("/app/web/static")
        );
        assert_eq!(
            static_dir_from_vars(Some("  "), Some("/legacy")),
            PathBuf::from("/legacy")
        );
        assert_eq!(
            static_dir_from_vars(None, None),
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/static")
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escaping_the_root() {
        let base = temp_base("symlink");
        let outside = temp_base("outside");
        std::fs::create_dir_all(base.join("uploads")).expect("uploads");
        let outside_file = outside.join("secret.txt");
        std::fs::write(&outside_file, b"secret").expect("outside file");
        std::os::unix::fs::symlink(&outside_file, base.join("uploads/link.txt")).expect("symlink");
        let result = resolve_upload_path(&base, "uploads/link.txt");
        assert!(result.is_err(), "{result:?}");

        std::os::unix::fs::symlink(&outside, base.join("uploads/dir")).expect("dir symlink");
        let result = resolve_upload_path(&base, "uploads/dir/new.txt");
        assert!(result.is_err(), "{result:?}");
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
