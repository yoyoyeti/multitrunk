use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use serde_json::{Map, Value};

/// Idempotently set `key` = `value` (a string) in the JSON object at `file`,
/// preserving all unrelated keys. Creates the file + parents if absent. A no-op
/// (no write) when the key already equals the value. Errors — never clobbers —
/// on a malformed or non-object existing file.
pub fn json_set(file: &Path, key: &str, value: &str) -> Result<()> {
    let mut obj = read_object(file)?;
    if obj.get(key).and_then(Value::as_str) == Some(value) {
        return Ok(());
    }
    obj.insert(key.to_string(), Value::String(value.to_string()));
    let mut text = serde_json::to_string_pretty(&Value::Object(obj)).context("serializing json")?;
    text.push('\n');
    atomic_write(file, text.as_bytes())
}

fn read_object(path: &Path) -> Result<Map<String, Value>> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            let v: Value = serde_json::from_str(&s)
                .with_context(|| format!("parsing existing {}", path.display()))?;
            match v {
                Value::Object(m) => Ok(m),
                _ => anyhow::bail!("{} is not a JSON object", path.display()),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn atomic_write(path: &Path, contents: &[u8]) -> Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let permissions = std::fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions());

    let mut temp_path = PathBuf::new();
    let mut temp_file = None;
    for _ in 0..100 {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        temp_path = parent.join(format!(
            ".mt-json-set-{}-{sequence}.tmp",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => {
                temp_file = Some(file);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating temporary file in {}", parent.display()));
            }
        }
    }
    let mut temp_file =
        temp_file.context("could not allocate a unique temporary JSON file after 100 attempts")?;

    let result = (|| -> Result<()> {
        if let Some(permissions) = permissions {
            temp_file
                .set_permissions(permissions)
                .with_context(|| format!("setting permissions on {}", temp_path.display()))?;
        }
        temp_file
            .write_all(contents)
            .with_context(|| format!("writing {}", temp_path.display()))?;
        temp_file
            .sync_all()
            .with_context(|| format!("syncing {}", temp_path.display()))?;
        drop(temp_file);
        std::fs::rename(&temp_path, path).with_context(|| format!("replacing {}", path.display()))
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_into_empty_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join(".claude/settings.local.json");
        json_set(&f, "autoMemoryDirectory", "~/shared/mem").unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(v["autoMemoryDirectory"], "~/shared/mem");
    }

    #[test]
    fn preserves_existing_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("s.json");
        std::fs::write(
            &f,
            r#"{"hooks":{"PostToolUse":[]},"autoMemoryDirectory":"/old"}"#,
        )
        .unwrap();
        json_set(&f, "autoMemoryDirectory", "/new").unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(v["autoMemoryDirectory"], "/new");
        assert!(v["hooks"]["PostToolUse"].is_array(), "existing keys kept");
    }

    #[test]
    fn idempotent_when_already_set() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("s.json");
        json_set(&f, "k", "/mem").unwrap();
        std::fs::write(&f, "{\n\n\n  \"k\":   \"/mem\"\n}\n").unwrap();
        let before = std::fs::read(&f).unwrap();
        json_set(&f, "k", "/mem").unwrap();
        assert_eq!(
            std::fs::read(&f).unwrap(),
            before,
            "idempotent call must not rewrite"
        );
    }

    #[test]
    fn rejects_non_object_file() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("s.json");
        std::fs::write(&f, "[1,2,3]").unwrap();
        assert!(json_set(&f, "k", "v").is_err());
    }

    #[test]
    fn rejects_blank_file_without_clobbering_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("s.json");
        let original = b" \n\t\r\n";
        std::fs::write(&f, original).unwrap();

        assert!(json_set(&f, "k", "v").is_err());
        assert_eq!(std::fs::read(&f).unwrap(), original);
    }

    #[test]
    fn rejects_malformed_file_without_clobbering_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("s.json");
        let original = br#"{"existing": true"#;
        std::fs::write(&f, original).unwrap();

        assert!(json_set(&f, "k", "v").is_err());
        assert_eq!(std::fs::read(&f).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn update_atomically_replaces_file_and_preserves_permissions() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("s.json");
        std::fs::write(&f, r#"{"k":"old"}"#).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        let before = std::fs::metadata(&f).unwrap();

        json_set(&f, "k", "new").unwrap();

        let after = std::fs::metadata(&f).unwrap();
        assert_ne!(
            after.ino(),
            before.ino(),
            "update must replace, not truncate"
        );
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            1,
            "temporary file must be cleaned up"
        );
    }
}
