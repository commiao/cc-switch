use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempfile::{tempdir, TempDir};
use zip::write::SimpleFileOptions;
use zip::DateTime;

use crate::error::AppError;
use crate::services::skill::SkillService;

use crate::services::sync_protocol::{
    io_context_localized, localized, MAX_SYNC_ARTIFACT_BYTES, REMOTE_SKILLS_ZIP,
};

/// Maximum number of entries allowed in a zip archive.
const MAX_EXTRACT_ENTRIES: usize = 10_000;
pub(crate) const SKILL_SYNC_METADATA_DIR: &str = ".cc-switch-sync";
pub(crate) const SKILL_PATH_MAP_FILE: &str = "skill-path-map.json";

pub(crate) struct SkillsBackup {
    _tmp: TempDir,
    backup_dir: PathBuf,
    ssot_path: PathBuf,
    existed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncedSkillPath {
    pub(crate) id: String,
    pub(crate) original_directory: String,
    pub(crate) archive_directory: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SkillPathMap {
    #[serde(default)]
    pub(crate) skills: Vec<SyncedSkillPath>,
}

pub(crate) fn skill_path_map_path(ssot: &Path) -> PathBuf {
    ssot.join(SKILL_SYNC_METADATA_DIR).join(SKILL_PATH_MAP_FILE)
}

pub(crate) fn zip_skills_for_sync(
    db: &crate::database::Database,
    dest_path: &Path,
) -> Result<(), AppError> {
    let source = SkillService::get_ssot_dir().map_err(|e| {
        localized(
            "webdav.sync.skills_ssot_dir_failed",
            format!("获取 Skills SSOT 目录失败: {e}"),
            format!("Failed to resolve Skills SSOT directory: {e}"),
        )
    })?;

    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
    }

    let tmp = tempdir().map_err(|e| {
        io_context_localized(
            "webdav.sync.skills_overlay_tmpdir_failed",
            "创建 skills 打包临时目录失败",
            "Failed to create temporary directory for skills packaging",
            e,
        )
    })?;
    let overlay = tmp.path().join("skills-overlay");
    if source.exists() {
        copy_dir_recursive(&source, &overlay)?;
    } else {
        fs::create_dir_all(&overlay).map_err(|e| AppError::io(&overlay, e))?;
    }
    let _ = fs::remove_dir_all(overlay.join(SKILL_SYNC_METADATA_DIR));

    let canonical_ssot = fs::canonicalize(&source).ok();
    let mut used_archive_dirs = collect_archive_dir_names(&overlay)?;
    let mut path_map = SkillPathMap::default();
    let skills = db.get_all_installed_skills()?;

    for skill in skills.values() {
        let source_dir = Path::new(&skill.directory);
        if !source_dir.is_absolute() {
            continue;
        }
        let skill_md = source_dir.join("SKILL.md");
        if !skill_md.is_file() {
            log::warn!(
                "[Sync] Skipping registered external skill without SKILL.md: {}",
                source_dir.display()
            );
            continue;
        }

        if let (Some(canonical_ssot), Ok(canonical_skill)) =
            (canonical_ssot.as_ref(), fs::canonicalize(source_dir))
        {
            if canonical_skill.starts_with(canonical_ssot) {
                if let Ok(rel) = canonical_skill.strip_prefix(canonical_ssot) {
                    let archive_directory = rel.to_string_lossy().replace('\\', "/");
                    if is_safe_archive_dir(&archive_directory)
                        && overlay.join(&archive_directory).join("SKILL.md").is_file()
                    {
                        path_map.skills.push(SyncedSkillPath {
                            id: skill.id.clone(),
                            original_directory: skill.directory.clone(),
                            archive_directory,
                        });
                    }
                }
                continue;
            }
        }

        let archive_directory =
            unique_archive_directory(skill, source_dir, &mut used_archive_dirs);
        let dest_dir = overlay.join(&archive_directory);
        copy_dir_recursive(source_dir, &dest_dir)?;
        path_map.skills.push(SyncedSkillPath {
            id: skill.id.clone(),
            original_directory: skill.directory.clone(),
            archive_directory,
        });
    }

    if !path_map.skills.is_empty() {
        let metadata_path = skill_path_map_path(&overlay);
        if let Some(parent) = metadata_path.parent() {
            fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
        }
        let metadata = serde_json::to_vec_pretty(&path_map)
            .map_err(|e| AppError::JsonSerialize { source: e })?;
        fs::write(&metadata_path, metadata).map_err(|e| AppError::io(&metadata_path, e))?;
    }

    let file = fs::File::create(dest_path).map_err(|e| AppError::io(dest_path, e))?;
    let mut writer = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(DateTime::default());

    let canonical_root = fs::canonicalize(&overlay).unwrap_or_else(|_| overlay.clone());
    let mut visited = HashSet::new();
    mark_visited_dir(&canonical_root, &mut visited)?;
    zip_dir_recursive(
        &canonical_root,
        &canonical_root,
        &mut writer,
        options,
        &mut visited,
    )?;

    writer.finish().map_err(|e| {
        localized(
            "webdav.sync.skills_zip_write_failed",
            format!("写入 skills.zip 失败: {e}"),
            format!("Failed to write skills.zip: {e}"),
        )
    })?;
    Ok(())
}

pub(crate) fn read_restored_skill_path_map(ssot: &Path) -> Result<Option<SkillPathMap>, AppError> {
    let path = skill_path_map_path(ssot);
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read(&path).map_err(|e| AppError::io(&path, e))?;
    let map: SkillPathMap = serde_json::from_slice(&raw).map_err(|e| AppError::json(&path, e))?;
    Ok(Some(map))
}

pub(crate) fn remove_restored_skill_path_map(ssot: &Path) {
    let metadata_dir = ssot.join(SKILL_SYNC_METADATA_DIR);
    let _ = fs::remove_file(metadata_dir.join(SKILL_PATH_MAP_FILE));
    let _ = fs::remove_dir(&metadata_dir);
}

pub(crate) fn restore_skills_zip(raw: &[u8]) -> Result<(), AppError> {
    let tmp = tempdir().map_err(|e| {
        io_context_localized(
            "webdav.sync.skills_extract_tmpdir_failed",
            "创建 skills 解压临时目录失败",
            "Failed to create temporary directory for skills extraction",
            e,
        )
    })?;
    let zip_path = tmp.path().join(REMOTE_SKILLS_ZIP);
    fs::write(&zip_path, raw).map_err(|e| AppError::io(&zip_path, e))?;

    let file = fs::File::open(&zip_path).map_err(|e| AppError::io(&zip_path, e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| {
        localized(
            "webdav.sync.skills_zip_parse_failed",
            format!("解析 skills.zip 失败: {e}"),
            format!("Failed to parse skills.zip: {e}"),
        )
    })?;

    let extracted = tmp.path().join("skills-extracted");
    fs::create_dir_all(&extracted).map_err(|e| AppError::io(&extracted, e))?;

    if archive.len() > MAX_EXTRACT_ENTRIES {
        return Err(localized(
            "webdav.sync.skills_zip_too_many_entries",
            format!(
                "skills.zip 条目数过多（{}），上限 {MAX_EXTRACT_ENTRIES}",
                archive.len()
            ),
            format!(
                "skills.zip has too many entries ({}), limit is {MAX_EXTRACT_ENTRIES}",
                archive.len()
            ),
        ));
    }

    let mut total_bytes: u64 = 0;
    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).map_err(|e| {
            localized(
                "webdav.sync.skills_zip_entry_read_failed",
                format!("读取 ZIP 项失败: {e}"),
                format!("Failed to read ZIP entry: {e}"),
            )
        })?;
        let Some(safe_name) = entry.enclosed_name() else {
            continue;
        };
        let out_path = extracted.join(safe_name);
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| AppError::io(&out_path, e))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
        }
        let mut out = fs::File::create(&out_path).map_err(|e| AppError::io(&out_path, e))?;
        let _written = copy_entry_with_total_limit(
            &mut entry,
            &mut out,
            &mut total_bytes,
            MAX_SYNC_ARTIFACT_BYTES,
            &out_path,
        )?;
    }

    let ssot = SkillService::get_ssot_dir().map_err(|e| {
        localized(
            "webdav.sync.skills_ssot_dir_failed",
            format!("获取 Skills SSOT 目录失败: {e}"),
            format!("Failed to resolve Skills SSOT directory: {e}"),
        )
    })?;
    let bak = ssot.with_extension("bak");

    if ssot.exists() {
        if bak.exists() {
            let _ = fs::remove_dir_all(&bak);
        }
        fs::rename(&ssot, &bak).map_err(|e| AppError::io(&ssot, e))?;
    }

    if let Err(e) = copy_dir_recursive(&extracted, &ssot) {
        if bak.exists() {
            let _ = fs::remove_dir_all(&ssot);
            let _ = fs::rename(&bak, &ssot);
        }
        return Err(e);
    }

    let _ = fs::remove_dir_all(&bak);
    Ok(())
}

pub(crate) fn backup_current_skills() -> Result<SkillsBackup, AppError> {
    let ssot = SkillService::get_ssot_dir().map_err(|e| {
        localized(
            "webdav.sync.skills_ssot_dir_failed",
            format!("获取 Skills SSOT 目录失败: {e}"),
            format!("Failed to resolve Skills SSOT directory: {e}"),
        )
    })?;
    let tmp = tempdir().map_err(|e| {
        io_context_localized(
            "webdav.sync.skills_backup_tmpdir_failed",
            "创建 skills 备份临时目录失败",
            "Failed to create temporary directory for skills backup",
            e,
        )
    })?;
    let backup_dir = tmp.path().join("skills-backup");

    let existed = ssot.exists();
    if existed {
        copy_dir_recursive(&ssot, &backup_dir)?;
    }

    Ok(SkillsBackup {
        _tmp: tmp,
        backup_dir,
        ssot_path: ssot,
        existed,
    })
}

pub(crate) fn restore_skills_from_backup(backup: &SkillsBackup) -> Result<(), AppError> {
    if backup.ssot_path.exists() {
        fs::remove_dir_all(&backup.ssot_path).map_err(|e| AppError::io(&backup.ssot_path, e))?;
    }

    if backup.existed {
        copy_dir_recursive(&backup.backup_dir, &backup.ssot_path)?;
    }

    Ok(())
}

fn zip_dir_recursive(
    root: &Path,
    current: &Path,
    writer: &mut zip::ZipWriter<fs::File>,
    options: SimpleFileOptions,
    visited: &mut HashSet<PathBuf>,
) -> Result<(), AppError> {
    let mut entries: Vec<_> = fs::read_dir(current)
        .map_err(|e| AppError::io(current, e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| AppError::io(current, e))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if name_str.starts_with('.') && name_str != SKILL_SYNC_METADATA_DIR {
            continue;
        }

        let real_path = match fs::canonicalize(&path) {
            Ok(p) if p.starts_with(root) => p,
            Ok(_) => {
                log::warn!(
                    "[WebDAV] Skipping symlink outside skills root: {}",
                    path.display()
                );
                continue;
            }
            Err(_) => path.clone(),
        };

        let rel = real_path
            .strip_prefix(root)
            .or_else(|_| path.strip_prefix(root))
            .map_err(|e| {
                localized(
                    "webdav.sync.zip_relative_path_failed",
                    format!("生成 ZIP 相对路径失败: {e}"),
                    format!("Failed to build relative ZIP path: {e}"),
                )
            })?;
        let rel_str = rel.to_string_lossy().replace('\\', "/");

        if real_path.is_dir() {
            if !mark_visited_dir(&real_path, visited)? {
                log::warn!(
                    "[WebDAV] Skipping already visited directory: {}",
                    real_path.display()
                );
                continue;
            }
            writer
                .add_directory(format!("{rel_str}/"), options)
                .map_err(|e| {
                    localized(
                        "webdav.sync.zip_add_directory_failed",
                        format!("写入 ZIP 目录失败: {e}"),
                        format!("Failed to write ZIP directory entry: {e}"),
                    )
                })?;
            zip_dir_recursive(root, &real_path, writer, options, visited)?;
        } else {
            writer.start_file(&rel_str, options).map_err(|e| {
                localized(
                    "webdav.sync.zip_start_file_failed",
                    format!("写入 ZIP 文件头失败: {e}"),
                    format!("Failed to start ZIP file entry: {e}"),
                )
            })?;
            let mut file = fs::File::open(&real_path).map_err(|e| AppError::io(&real_path, e))?;
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .map_err(|e| AppError::io(&real_path, e))?;
            writer.write_all(&buf).map_err(|e| {
                localized(
                    "webdav.sync.zip_write_file_failed",
                    format!("写入 ZIP 文件内容失败: {e}"),
                    format!("Failed to write ZIP file content: {e}"),
                )
            })?;
        }
    }
    Ok(())
}

fn collect_archive_dir_names(root: &Path) -> Result<HashSet<String>, AppError> {
    let mut names = HashSet::new();
    if !root.exists() {
        return Ok(names);
    }
    for entry in fs::read_dir(root).map_err(|e| AppError::io(root, e))? {
        let entry = entry.map_err(|e| AppError::io(root, e))?;
        if entry.path().is_dir() {
            names.insert(entry.file_name().to_string_lossy().to_lowercase());
        }
    }
    Ok(names)
}

fn unique_archive_directory(
    skill: &crate::app_config::InstalledSkill,
    source_dir: &Path,
    used: &mut HashSet<String>,
) -> String {
    let mut candidate = sanitize_archive_dir_name(&skill.directory)
        .or_else(|| sanitize_archive_dir_name(&skill.name))
        .or_else(|| {
            source_dir
                .file_name()
                .and_then(|name| sanitize_archive_dir_name(&name.to_string_lossy()))
        })
        .unwrap_or_else(|| "skill".to_string());

    if used.insert(candidate.to_lowercase()) {
        return candidate;
    }

    let suffix = short_stable_suffix(&format!("{}:{}", skill.id, skill.directory));
    candidate = format!("{candidate}-{suffix}");
    if used.insert(candidate.to_lowercase()) {
        return candidate;
    }

    let mut counter = 2;
    loop {
        let next = format!("{candidate}-{counter}");
        if used.insert(next.to_lowercase()) {
            return next;
        }
        counter += 1;
    }
}

fn sanitize_archive_dir_name(raw: &str) -> Option<String> {
    let last_segment = Path::new(raw)
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| raw.to_string());
    let mut out = String::new();
    for ch in last_segment.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else if ch.is_whitespace() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches(['.', '-', '_']).to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

pub(crate) fn is_safe_archive_dir(raw: &str) -> bool {
    let path = Path::new(raw);
    if raw.is_empty() || path.is_absolute() {
        return false;
    }
    path.components().all(|component| {
        matches!(component, Component::Normal(name) if !name.to_string_lossy().starts_with('.'))
    })
}

fn short_stable_suffix(raw: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let hash = format!("{:x}", hasher.finalize());
    hash[..8].to_string()
}

fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<(), AppError> {
    let mut visited = HashSet::new();
    copy_dir_recursive_inner(src, dest, &mut visited)
}

fn copy_dir_recursive_inner(
    src: &Path,
    dest: &Path,
    visited: &mut HashSet<PathBuf>,
) -> Result<(), AppError> {
    if !src.exists() {
        return Ok(());
    }
    if !mark_visited_dir(src, visited)? {
        log::warn!(
            "[WebDAV] Skipping already visited copy path: {}",
            src.display()
        );
        return Ok(());
    }
    fs::create_dir_all(dest).map_err(|e| AppError::io(dest, e))?;
    for entry in fs::read_dir(src).map_err(|e| AppError::io(src, e))? {
        let entry = entry.map_err(|e| AppError::io(src, e))?;
        let path = entry.path();
        let dest_path = dest.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive_inner(&path, &dest_path, visited)?;
        } else {
            fs::copy(&path, &dest_path).map_err(|e| AppError::io(&dest_path, e))?;
        }
    }
    Ok(())
}

fn mark_visited_dir(path: &Path, visited: &mut HashSet<PathBuf>) -> Result<bool, AppError> {
    let canonical = fs::canonicalize(path).map_err(|e| AppError::io(path, e))?;
    Ok(visited.insert(canonical))
}

fn copy_entry_with_total_limit<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    total_bytes: &mut u64,
    max_total_bytes: u64,
    out_path: &Path,
) -> Result<u64, AppError> {
    let mut buffer = [0u8; 16 * 1024];
    let mut written = 0u64;
    loop {
        let n = reader
            .read(&mut buffer)
            .map_err(|e| AppError::io(out_path, e))?;
        if n == 0 {
            break;
        }

        if total_bytes.saturating_add(n as u64) > max_total_bytes {
            let max_mb = max_total_bytes / 1024 / 1024;
            return Err(localized(
                "webdav.sync.skills_zip_too_large",
                format!("skills.zip 解压后体积超过上限（{max_mb} MB）"),
                format!("skills.zip extracted size exceeds limit ({max_mb} MB)"),
            ));
        }

        writer
            .write_all(&buffer[..n])
            .map_err(|e| AppError::io(out_path, e))?;
        *total_bytes += n as u64;
        written += n as u64;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::{
        copy_entry_with_total_limit, is_safe_archive_dir, mark_visited_dir,
        sanitize_archive_dir_name, unique_archive_directory, SKILL_SYNC_METADATA_DIR,
    };
    use crate::app_config::{InstalledSkill, SkillApps};
    use std::collections::HashSet;
    use std::io::Cursor;
    use std::path::Path;
    use tempfile::tempdir;

    #[test]
    fn mark_visited_dir_tracks_canonical_duplicates() {
        let temp = tempdir().expect("tempdir");
        let dir = temp.path().join("skills");
        std::fs::create_dir_all(&dir).expect("create dir");

        let mut visited = HashSet::new();
        assert!(mark_visited_dir(&dir, &mut visited).expect("first visit"));
        assert!(!mark_visited_dir(&dir, &mut visited).expect("second visit"));
    }

    #[test]
    fn copy_entry_with_total_limit_rejects_oversized_stream_before_write() {
        let mut reader = Cursor::new(vec![1u8; 16]);
        let mut writer = Vec::new();
        let mut total_bytes = 0u64;

        let err = copy_entry_with_total_limit(
            &mut reader,
            &mut writer,
            &mut total_bytes,
            8,
            Path::new("skills-extracted/file.bin"),
        )
        .expect_err("stream larger than limit should be rejected");
        assert!(
            err.to_string().contains("too large") || err.to_string().contains("超过"),
            "unexpected error: {err}"
        );
        assert_eq!(
            writer.len(),
            0,
            "should not write when the first chunk exceeds limit"
        );
    }

    #[test]
    fn safe_archive_dir_rejects_absolute_parent_and_hidden_paths() {
        assert!(is_safe_archive_dir("calendar"));
        assert!(is_safe_archive_dir("openclaw/calendar"));
        assert!(!is_safe_archive_dir("/home/admin/clawd/skills/calendar"));
        assert!(!is_safe_archive_dir("../calendar"));
        assert!(!is_safe_archive_dir(".hidden"));
        assert!(!is_safe_archive_dir("calendar/../task"));
        assert!(!is_safe_archive_dir(""));
    }

    #[test]
    fn sanitize_archive_dir_name_uses_last_path_segment() {
        assert_eq!(
            sanitize_archive_dir_name("/home/admin/clawd/skills/calendar").as_deref(),
            Some("calendar")
        );
        assert_eq!(
            sanitize_archive_dir_name("My Skill!").as_deref(),
            Some("My-Skill")
        );
        assert_eq!(sanitize_archive_dir_name("...").as_deref(), None);
    }

    #[test]
    fn unique_archive_directory_adds_stable_suffix_on_collision() {
        let skill = InstalledSkill {
            id: "local:/home/admin/clawd/skills/calendar".to_string(),
            name: "Calendar".to_string(),
            description: None,
            directory: "/home/admin/clawd/skills/calendar".to_string(),
            repo_owner: None,
            repo_name: None,
            repo_branch: None,
            readme_url: None,
            apps: SkillApps::default(),
            installed_at: 0,
            content_hash: None,
            updated_at: 0,
        };
        let mut used = HashSet::from(["calendar".to_string()]);

        let first = unique_archive_directory(
            &skill,
            Path::new("/home/admin/clawd/skills/calendar"),
            &mut used,
        );
        let second = unique_archive_directory(
            &skill,
            Path::new("/home/admin/clawd/skills/calendar"),
            &mut used,
        );

        assert!(first.starts_with("calendar-"));
        assert_ne!(first, "calendar");
        assert_ne!(second, first);
    }

    #[test]
    fn metadata_dir_is_the_only_hidden_directory_allowed_in_zip() {
        assert_eq!(SKILL_SYNC_METADATA_DIR, ".cc-switch-sync");
    }
}
