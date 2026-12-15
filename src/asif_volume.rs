//! Local macOS named disks. The image lives outside the machine's directory.
//! Disk Arbitration owns the attachment and resolves the same image to its
//! current device, so a stale BSD device number is never kept on disk.

use crate::mighty_volume::Mount;
use crate::{Error, Result};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn fail(message: impl Into<String>) -> Error {
    Error::agent("ASIF volume", message)
}

fn store_dir() -> Result<PathBuf> {
    let store = smolvm_paths::data_local_dir()
        .ok_or_else(|| fail("no local application data directory"))?
        .join("smolvm/asif-volumes");
    match std::fs::symlink_metadata(&store) {
        Ok(metadata) if metadata.is_dir() => (),
        Ok(_) => return Err(fail("the ASIF store must be a directory")),
        Err(error) if error.kind() == ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    Ok(store)
}

fn image_path(name: &str) -> Result<PathBuf> {
    Ok(store_dir()?.join(format!("{name}.asif")))
}

pub(crate) fn holder_file(name: &str) -> Result<PathBuf> {
    let store = store_dir()?;
    let parent = store.parent().ok_or_else(|| fail("no ASIF store parent"))?;
    std::fs::create_dir_all(parent)?;
    match std::fs::DirBuilder::new().mode(0o700).create(&store) {
        Ok(()) => (),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    if !std::fs::symlink_metadata(&store)?.is_dir() {
        return Err(fail("the ASIF store must be a directory"));
    }
    Ok(store.join(format!(".{name}.holder")))
}

fn diskutil(command: &mut Command) -> Result<Output> {
    let output = command.stdin(Stdio::null()).output()?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(fail(format!(
            "diskutil failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

fn image_exists(image: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(image) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(fail(format!(
            "{} is not a regular image file",
            image.display()
        ))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn ensure_image(mount: &Mount) -> Result<()> {
    let image = image_path(&mount.volume.name)?;
    if image_exists(&image)? {
        return Ok(());
    }
    if mount.read_only {
        return Err(fail(
            "mount a new volume read/write to initialize its filesystem",
        ));
    }
    let directory = image
        .parent()
        .ok_or_else(|| fail("no image parent directory"))?;
    let staging = tempfile::tempdir_in(directory)?;
    let pending = staging.path().join("volume.asif");
    let size = format!("{}GiB", mount.volume.size_gib.unwrap_or(20));
    diskutil(
        Command::new("/usr/sbin/diskutil")
            .args([
                "image", "create", "blank", "--fs", "none", "--format", "ASIF", "--size", &size,
            ])
            .arg(&pending),
    )?;
    std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o600))?;
    // Publish a complete image atomically without overwriting an existing disk.
    std::fs::hard_link(&pending, &image)?;
    Ok(())
}

fn whole_disk(entities: &serde_json::Value) -> Result<PathBuf> {
    let mut devices = entities
        .get("system-entities")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| fail("missing diskutil attachment entities"))?
        .iter()
        .filter_map(|entity| entity.get("dev-entry").and_then(serde_json::Value::as_str))
        .filter(|name| {
            name.strip_prefix("disk").is_some_and(|unit| {
                !unit.is_empty() && unit.bytes().all(|byte| byte.is_ascii_digit())
            })
        });
    match (devices.next(), devices.next()) {
        (Some(device), None) => Ok(Path::new("/dev").join(device)),
        _ => Err(fail(
            "expected exactly one whole disk for the ASIF attachment",
        )),
    }
}

pub(crate) fn attach(name: &str) -> Result<PathBuf> {
    let image = image_path(name)?;
    if !image_exists(&image)? {
        return Err(fail(format!("{} is missing", image.display())));
    }
    let output = diskutil(
        Command::new("/usr/sbin/diskutil")
            .args(["image", "attach", "--noMount", "--plist"])
            .arg(image),
    )?;
    let mut converter = Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = converter
        .stdin
        .take()
        .ok_or_else(|| fail("missing plutil stdin"))?;
    let write = input.write_all(&output.stdout);
    drop(input);
    let converted = converter.wait_with_output()?;
    write?;
    if !converted.status.success() {
        return Err(fail(format!(
            "reading diskutil attachment: {}",
            String::from_utf8_lossy(&converted.stderr).trim()
        )));
    }
    let entities = serde_json::from_slice(&converted.stdout)
        .map_err(|error| fail(format!("invalid diskutil attachment: {error}")))?;
    whole_disk(&entities)
}

pub(crate) fn eject(name: &str) -> Result<()> {
    if image_exists(&image_path(name)?)? {
        let device = attach(name)?;
        diskutil(Command::new("/usr/sbin/diskutil").arg("eject").arg(device))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_accepts_only_one_whole_disk() {
        let device = |names: &[&str]| {
            whole_disk(&serde_json::json!({
                "system-entities": names.iter().map(|name| serde_json::json!({"dev-entry": name})).collect::<Vec<_>>()
            }))
        };
        assert_eq!(
            device(&["disk4", "disk4s1"]).unwrap(),
            Path::new("/dev/disk4")
        );
        assert!(device(&["disk4", "disk5"]).is_err());
        assert!(device(&["disk4s1", "/dev/disk4", "disk../null"]).is_err());
    }
}
