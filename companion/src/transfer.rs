use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

pub const MAX_TRANSFER_BYTES: u64 = 1024 * 1024 * 1024;
pub const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 20_000;
const MAX_ENTRY_NAME_BYTES: usize = 1_024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferOffer {
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub source_host: String,
    pub contains_executable_content: bool,
}

pub fn inspect_offer(path: &Path, source_host: &str) -> Result<TransferOffer> {
    let metadata = std::fs::metadata(path)?;
    if !metadata.is_file() || metadata.len() > MAX_TRANSFER_BYTES {
        bail!("chart transfer must be a file no larger than 1 GiB");
    }
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let mut executable = false;
    let mut archive = zip::ZipArchive::new(File::open(path)?)
        .context("transferred chart is not a valid ZIP archive")?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        bail!("chart package contains too many files");
    }
    let mut expanded = 0u64;
    for index in 0..archive.len() {
        let item = archive.by_index(index)?;
        validate_entry(&item)?;
        expanded = expanded.saturating_add(item.size());
        if expanded > MAX_TRANSFER_BYTES {
            bail!("expanded chart package exceeds 1 GiB");
        }
        if !item.is_dir() {
            executable |= executable_extension(Path::new(item.name()));
            if let Some(enclosed) = item.enclosed_name() {
                executable |= executable_extension(&enclosed);
            }
        }
    }
    Ok(TransferOffer {
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        size: metadata.len(),
        sha256: hex::encode(hasher.finalize()),
        source_host: source_host.to_owned(),
        contains_executable_content: executable,
    })
}

/// Materializes a selected chart directory or archive as a managed file under
/// `transfer-outgoing/` for QUIC transport. Original user `.zip` packages are
/// always copied into `destination` so cleanup can never delete host charts.
pub fn archive_chart_directory(source: &Path, destination: &Path) -> Result<PathBuf> {
    if !source.is_file() && !source.is_dir() {
        bail!("selected custom chart package no longer exists");
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = destination.with_extension("partial");
    if source.is_file() {
        let metadata = std::fs::metadata(source)?;
        if metadata.len() > MAX_TRANSFER_BYTES {
            bail!("chart package exceeds the 1 GiB transfer limit");
        }
        let stage_result = (|| -> Result<()> {
            let input = File::open(source)?;
            let mut output = File::create(&temporary)?;
            let copied = std::io::copy(
                &mut input.take(MAX_TRANSFER_BYTES.saturating_add(1)),
                &mut output,
            )?;
            if copied > MAX_TRANSFER_BYTES {
                bail!("chart package exceeds the 1 GiB transfer limit");
            }
            output.flush()?;
            drop(output);
            crate::exports::replace_file(&temporary, destination)?;
            Ok(())
        })();
        if let Err(error) = stage_result {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        return Ok(destination.to_path_buf());
    }
    let archive_result = (|| -> Result<()> {
        let file = File::create(&temporary)?;
        let mut archive = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut count = 0usize;
        let mut total = 0u64;
        for entry in walkdir::WalkDir::new(source).follow_links(false) {
            let entry = entry?;
            if entry.file_type().is_symlink() || entry.path() == source {
                continue;
            }
            count += 1;
            if count > MAX_ARCHIVE_ENTRIES {
                bail!("chart package contains too many files");
            }
            let relative = entry.path().strip_prefix(source)?;
            let name = relative.to_string_lossy().replace('\\', "/");
            if entry.file_type().is_dir() {
                archive.add_directory(format!("{name}/"), options)?;
                continue;
            }
            total = total.saturating_add(entry.metadata()?.len());
            if total > MAX_TRANSFER_BYTES {
                bail!("chart package exceeds the 1 GiB transfer limit");
            }
            archive.start_file(name, options)?;
            let mut input = File::open(entry.path())?;
            std::io::copy(&mut input, &mut archive)?;
        }
        let mut file = archive.finish()?;
        file.flush()?;
        drop(file);
        if std::fs::metadata(&temporary)?.len() > MAX_TRANSFER_BYTES {
            bail!("compressed chart package exceeds the 1 GiB transfer limit");
        }
        crate::exports::replace_file(&temporary, destination)?;
        Ok(())
    })();
    if let Err(error) = archive_result {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(destination.to_path_buf())
}

pub fn install_received_package(
    archive_path: &Path,
    expected_hash: &str,
    imports_directory: &Path,
    executable_content_confirmed: bool,
) -> Result<PathBuf> {
    install_received_package_inner(
        archive_path,
        expected_hash,
        None,
        imports_directory,
        None,
        executable_content_confirmed,
    )
}

pub fn install_received_package_verified(
    archive_path: &Path,
    expected_archive_hash: &str,
    expected_chart_hash: &str,
    imports_directory: &Path,
    hash_index_directory: &Path,
    executable_content_confirmed: bool,
) -> Result<PathBuf> {
    install_received_package_inner(
        archive_path,
        expected_archive_hash,
        Some(expected_chart_hash),
        imports_directory,
        Some(hash_index_directory),
        executable_content_confirmed,
    )
}

fn install_received_package_inner(
    archive_path: &Path,
    expected_hash: &str,
    expected_chart_hash: Option<&str>,
    imports_directory: &Path,
    hash_index_directory: Option<&Path>,
    executable_content_confirmed: bool,
) -> Result<PathBuf> {
    let offer = inspect_offer(archive_path, "room host")?;
    if !offer.sha256.eq_ignore_ascii_case(expected_hash) {
        bail!("transferred chart hash does not match the host offer");
    }
    if offer.contains_executable_content && !executable_content_confirmed {
        bail!(
            "this chart contains scripts or executable content and requires explicit confirmation"
        );
    }
    let destination = imports_directory.join(&offer.sha256);
    if destination.exists() {
        if let Some(expected_canonical) = expected_chart_hash {
            let existed_verified = destination.join(".bbt-chart-hash").is_file();
            let canonical_result = if let Some(hash_index) = hash_index_directory {
                crate::chart_hash::canonical_chart_hash_cached(&destination, hash_index)
            } else {
                crate::chart_hash::canonical_chart_hash(&destination)
            };
            match canonical_result {
                Ok(canonical) if canonical.hash == expected_canonical => {
                    if !existed_verified {
                        std::fs::write(
                            destination.join(".bbt-chart-hash"),
                            format!("{}\n", canonical.hash),
                        )?;
                    }
                }
                Ok(_) => {
                    if !existed_verified {
                        let _ = std::fs::remove_dir_all(&destination);
                    }
                    bail!(
                        "transferred archive passed SHA-256 but its canonical chart hash is wrong"
                    );
                }
                Err(error) => {
                    if !existed_verified {
                        let _ = std::fs::remove_dir_all(&destination);
                    }
                    return Err(error);
                }
            }
        }
        return Ok(destination);
    }
    std::fs::create_dir_all(imports_directory)?;
    let temporary = imports_directory.join(format!(".{}.partial", offer.sha256));
    if temporary.exists() {
        std::fs::remove_dir_all(&temporary)?;
    }
    std::fs::create_dir_all(&temporary)?;
    let staging_result = (|| -> Result<()> {
        extract_checked(archive_path, &temporary)?;
        if let Some(expected_canonical) = expected_chart_hash {
            let canonical = crate::chart_hash::canonical_chart_hash(&temporary)?;
            if canonical.hash != expected_canonical {
                bail!("transferred archive passed SHA-256 but its canonical chart hash is wrong");
            }
            std::fs::write(
                temporary.join(".bbt-chart-hash"),
                format!("{}\n", canonical.hash),
            )?;
        }
        let mut receipt = File::create(temporary.join(".bbt-import.json"))?;
        serde_json::to_writer_pretty(&mut receipt, &offer)?;
        receipt.write_all(b"\n")?;
        Ok(())
    })();
    if let Err(error) = staging_result {
        let _ = std::fs::remove_dir_all(&temporary);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temporary, &destination) {
        let _ = std::fs::remove_dir_all(&temporary);
        return Err(error.into());
    }
    if let Some(hash_index) = hash_index_directory {
        let _ = crate::chart_hash::canonical_chart_hash_cached(&destination, hash_index);
    }
    evict_cache(imports_directory, Some(&offer.sha256))?;
    Ok(destination)
}

/// Returns the on-disk size of BBT's isolated Online cache. Transferred charts
/// are never registered in the user's normal Custom Levels directory.
pub fn cache_size(imports_directory: &Path) -> u64 {
    directory_size(imports_directory).unwrap_or(0)
}

/// Clears every inactive managed package while protecting the chart currently
/// mounted by Online. Partial transfers are always safe to remove.
pub fn clear_cache(imports_directory: &Path, active_hash: Option<&str>) -> Result<u64> {
    if !imports_directory.exists() {
        return Ok(0);
    }
    let before = cache_size(imports_directory);
    for entry in std::fs::read_dir(imports_directory)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches_active_chart(&path, &name, active_hash) {
            continue;
        }
        if path.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(before.saturating_sub(cache_size(imports_directory)))
}

/// Enforces the 2 GiB LRU budget after an accepted transfer. Directory
/// modification time is the cache access clock; the active chart is pinned.
pub fn evict_cache(imports_directory: &Path, active_hash: Option<&str>) -> Result<()> {
    if cache_size(imports_directory) <= MAX_CACHE_BYTES {
        return Ok(());
    }
    let mut entries = std::fs::read_dir(imports_directory)?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            !matches_active_chart(&path, &name, active_hash)
        })
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| {
        entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    });
    for entry in entries {
        if cache_size(imports_directory) <= MAX_CACHE_BYTES {
            break;
        }
        std::fs::remove_dir_all(entry.path())?;
    }
    Ok(())
}

fn matches_active_chart(entry_path: &Path, entry_name: &str, active_hash: Option<&str>) -> bool {
    let Some(active) = active_hash else {
        return false;
    };
    if active.eq_ignore_ascii_case(entry_name) {
        return true;
    }
    entry_path.is_dir()
        && std::fs::read_to_string(entry_path.join(".bbt-chart-hash"))
            .ok()
            .is_some_and(|stored| stored.trim().eq_ignore_ascii_case(active))
}

fn directory_size(path: &Path) -> Result<u64> {
    if !path.exists() {
        return Ok(0);
    }
    let mut total = 0u64;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        total = total.saturating_add(if metadata.is_dir() {
            directory_size(&entry.path())?
        } else {
            metadata.len()
        });
    }
    Ok(total)
}

fn extract_checked(archive_path: &Path, destination: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(File::open(archive_path)?)?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        bail!("chart package contains too many files");
    }
    let canonical_destination = std::fs::canonicalize(destination)?;
    let mut expanded = 0u64;
    let mut copied_total = 0u64;
    for index in 0..archive.len() {
        let item = archive.by_index(index)?;
        validate_entry(&item)?;
        expanded = expanded.saturating_add(item.size());
        if expanded > MAX_TRANSFER_BYTES {
            bail!("expanded chart package exceeds 1 GiB");
        }
        let relative = item
            .enclosed_name()
            .context("archive path escapes its destination")?;
        let output = destination.join(relative);
        if item.is_dir() {
            std::fs::create_dir_all(&output)?;
            continue;
        }
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let canonical_parent = std::fs::canonicalize(output.parent().unwrap_or(destination))?;
        if !canonical_parent.starts_with(&canonical_destination) {
            bail!("archive entry escapes BBT Imports");
        }
        let mut file = File::create(&output)?;
        let remaining = MAX_TRANSFER_BYTES.saturating_sub(copied_total);
        let copied = std::io::copy(&mut item.take(remaining.saturating_add(1)), &mut file)?;
        if copied > remaining {
            bail!("expanded chart package exceeds 1 GiB");
        }
        copied_total = copied_total.saturating_add(copied);
    }
    Ok(())
}

fn validate_entry<R: Read>(item: &zip::read::ZipFile<'_, R>) -> Result<()> {
    let raw = item.name().replace('\\', "/");
    if raw.len() > MAX_ENTRY_NAME_BYTES {
        bail!("archive entry name exceeds the safety limit");
    }
    if raw.chars().any(|c| (c as u32) <= 0x1f) {
        bail!("archive entry name contains control characters: {raw}");
    }
    let path = Path::new(&raw);
    if raw.starts_with('/') || raw.starts_with("//") || raw.contains(':') {
        bail!("archive contains an absolute or device path: {raw}");
    }
    if path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        bail!("archive contains path traversal: {raw}");
    }
    let trimmed_raw = raw.trim_end_matches('/');
    if !item.is_dir()
        && (trimmed_raw.is_empty() || trimmed_raw == "." || trimmed_raw.ends_with("/."))
    {
        bail!("archive entry has an invalid file name: {raw}");
    }
    let enclosed = item
        .enclosed_name()
        .context("archive path escapes its destination")?;
    if !item.is_dir() && enclosed.file_name().is_none() {
        bail!("archive entry has an empty file name: {raw}");
    }
    for component in path.components() {
        if let Component::Normal(part) = component {
            let segment = part
                .to_str()
                .context("archive entry component is not valid UTF-8")?;
            validate_windows_component(segment, &raw)?;
        }
    }
    if item
        .unix_mode()
        .is_some_and(|mode| mode & 0o170000 == 0o120000)
    {
        bail!("archive links are not allowed: {raw}");
    }
    Ok(())
}

fn validate_windows_component(segment: &str, raw: &str) -> Result<()> {
    if segment.ends_with('.')
        || segment
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_whitespace())
    {
        bail!("archive entry has a trailing dot or whitespace: {raw}");
    }
    if segment
        .chars()
        .any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*') || (c as u32) <= 0x1f)
    {
        bail!("archive entry contains illegal Windows filename characters: {raw}");
    }
    if is_windows_reserved_device_name(segment) {
        bail!("archive entry uses a reserved Windows device name: {raw}");
    }
    Ok(())
}

fn is_windows_reserved_device_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end_matches(|c: char| c.is_ascii_whitespace());
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn executable_extension(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/");
    let Some(file_name) = Path::new(&normalized)
        .file_name()
        .and_then(|value| value.to_str())
    else {
        return false;
    };
    let trimmed = file_name.trim_end_matches(|c: char| c == '.' || c.is_ascii_whitespace());
    Path::new(trimmed)
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "exe"
                    | "dll"
                    | "com"
                    | "scr"
                    | "msi"
                    | "bat"
                    | "cmd"
                    | "ps1"
                    | "vbs"
                    | "js"
                    | "lua"
                    | "luac"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn archive(path: &Path, name: &str) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(b"chart").unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn installs_by_hash_without_overwriting_other_charts() {
        let root = std::env::temp_dir().join(format!("bbt-transfer-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&root).unwrap();
        let package = root.join("chart.zip");
        archive(&package, "level.json");
        let offer = inspect_offer(&package, "Host").unwrap();
        let installed =
            install_received_package(&package, &offer.sha256, &root.join("imports"), true).unwrap();
        assert!(installed.join("level.json").is_file());
        assert_eq!(
            install_received_package(&package, &offer.sha256, &root.join("imports"), true).unwrap(),
            installed
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_path_traversal_and_requires_script_confirmation() {
        let root = std::env::temp_dir().join(format!("bbt-transfer-bad-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&root).unwrap();
        let bad = root.join("bad.zip");
        archive(&bad, "../escape.txt");
        assert!(inspect_offer(&bad, "Host").is_err());
        let scripted = root.join("scripted.zip");
        archive(&scripted, "events.lua");
        let offer = inspect_offer(&scripted, "Host").unwrap();
        assert!(
            install_received_package(&scripted, &offer.sha256, &root.join("imports"), false)
                .is_err()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cache_clear_protects_the_active_chart() {
        let root = std::env::temp_dir().join(format!("bbt-cache-{}", rand::random::<u64>()));
        std::fs::create_dir_all(root.join("active")).unwrap();
        std::fs::create_dir_all(root.join("old")).unwrap();
        std::fs::write(root.join("active/level.json"), b"active").unwrap();
        std::fs::write(root.join("old/level.json"), b"old").unwrap();
        assert!(clear_cache(&root, Some("active")).unwrap() > 0);
        assert!(root.join("active/level.json").is_file());
        assert!(!root.join("old").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_archive_hash_mismatch_without_leaving_a_partial_install() {
        let root =
            std::env::temp_dir().join(format!("bbt-transfer-hash-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&root).unwrap();
        let package = root.join("chart.zip");
        archive(&package, "level.json");
        let imports = root.join("imports");
        assert!(install_received_package(&package, &"0".repeat(64), &imports, true).is_err());
        assert!(!imports.exists() || std::fs::read_dir(&imports).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn archives_a_selected_directory_for_host_fallback() {
        let root =
            std::env::temp_dir().join(format!("bbt-transfer-archive-{}", rand::random::<u64>()));
        let chart = root.join("chart");
        std::fs::create_dir_all(chart.join("audio")).unwrap();
        std::fs::write(chart.join("level.json"), b"chart").unwrap();
        std::fs::write(chart.join("audio/song.ogg"), b"audio").unwrap();
        let package = archive_chart_directory(&chart, &root.join("out/chart.zip")).unwrap();
        let offer = inspect_offer(&package, "Host").unwrap();
        assert!(offer.size > 0);
        let installed =
            install_received_package(&package, &offer.sha256, &root.join("imports"), true).unwrap();
        assert!(installed.join("level.json").is_file());
        assert!(installed.join("audio/song.ogg").is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn stages_existing_zip_into_managed_destination_without_exposing_source() {
        let root =
            std::env::temp_dir().join(format!("bbt-transfer-stage-zip-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&root).unwrap();
        let original = root.join("Custom Levels").join("MyChart.zip");
        std::fs::create_dir_all(original.parent().unwrap()).unwrap();
        archive(&original, "level.json");
        let original_bytes = std::fs::read(&original).unwrap();

        let destination = root.join("transfer-outgoing").join("req-1.zip");
        let staged = archive_chart_directory(&original, &destination).unwrap();
        assert_eq!(staged, destination);
        assert_ne!(staged, original);
        assert_eq!(std::fs::read(&staged).unwrap(), original_bytes);

        std::fs::remove_file(&staged).unwrap();
        assert!(original.is_file());
        assert_eq!(std::fs::read(&original).unwrap(), original_bytes);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_windows_trailing_dots_spaces_reserved_names_and_illegal_chars() {
        let root = std::env::temp_dir().join(format!(
            "bbt-transfer-win-security-{}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let forbidden = [
            "events.lua.",
            "events.lua ",
            "events.lua.. ",
            "events.lua\t",
            "sub./level.json",
            "sub /level.json",
            "events.lua/.",
            "CON",
            "con.lua",
            "PRN.txt",
            "aux.json",
            "NUL",
            "COM1",
            "com9.ogg",
            "LPT1",
            "lpt9.json",
            "CON .txt",
            "sub/NUL.lua",
            "bad<name.json",
            "bad>name.json",
            "bad\"name.json",
            "bad|name.json",
            "bad?name.json",
            "bad*name.json",
            "bad\x01name.json",
            "bad\nname.json",
        ];
        for (index, entry_name) in forbidden.iter().enumerate() {
            let package = root.join(format!("bad-{index}.zip"));
            archive(&package, entry_name);
            assert!(
                inspect_offer(&package, "Host").is_err(),
                "expected archive entry {entry_name:?} to be rejected"
            );
        }

        // Legitimate ./ prefixed entry remains accepted.
        let benign = root.join("benign.zip");
        archive(&benign, "./level.json");
        let offer = inspect_offer(&benign, "Host").unwrap();
        assert!(!offer.contains_executable_content);

        // Hardened executable extension detection covers trailing dots/spaces and luac.
        assert!(executable_extension(Path::new("events.lua.")));
        assert!(executable_extension(Path::new("events.lua ")));
        assert!(executable_extension(Path::new("events.lua . . ")));
        assert!(executable_extension(Path::new("scripts/events.luac")));
        assert!(executable_extension(Path::new("scripts\\events.LUAC.. ")));
        assert!(!executable_extension(Path::new("level.json")));

        let luac_pkg = root.join("compiled.zip");
        archive(&luac_pkg, "events.luac");
        let luac_offer = inspect_offer(&luac_pkg, "Host").unwrap();
        assert!(luac_offer.contains_executable_content);
        assert!(install_received_package(
            &luac_pkg,
            &luac_offer.sha256,
            &root.join("imports"),
            false
        )
        .is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn clear_cache_protects_active_chart_matched_by_canonical_hash_marker() {
        let root = std::env::temp_dir().join(format!(
            "bbt-cache-canonical-protect-{}",
            rand::random::<u64>()
        ));
        let active_dir = root.join("a".repeat(64));
        let old_dir = root.join("b".repeat(64));
        std::fs::create_dir_all(&active_dir).unwrap();
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(active_dir.join("level.json"), b"active").unwrap();
        std::fs::write(
            active_dir.join(".bbt-chart-hash"),
            format!("{}\n", "c".repeat(64)),
        )
        .unwrap();
        std::fs::write(old_dir.join("level.json"), b"old").unwrap();
        std::fs::write(
            old_dir.join(".bbt-chart-hash"),
            format!("{}\n", "d".repeat(64)),
        )
        .unwrap();

        let reclaimed = clear_cache(&root, Some(&"c".repeat(64))).unwrap();
        assert!(reclaimed > 0);
        assert!(active_dir.join("level.json").is_file());
        assert!(!old_dir.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn verified_install_cleans_up_staging_on_canonical_hash_mismatch() {
        let root = std::env::temp_dir().join(format!(
            "bbt-transfer-canonical-mismatch-{}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let package = root.join("chart.zip");
        archive(&package, "level.json");
        let offer = inspect_offer(&package, "Host").unwrap();
        let imports = root.join("chart-cache");
        let hash_index = root.join("chart-hash-index");

        let err = install_received_package_verified(
            &package,
            &offer.sha256,
            &"f".repeat(64),
            &imports,
            &hash_index,
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains("canonical chart hash"));
        assert!(!imports.join(&offer.sha256).exists());
        assert!(std::fs::read_dir(&imports).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(root);
    }
}
