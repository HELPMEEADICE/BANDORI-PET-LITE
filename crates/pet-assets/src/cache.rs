//! Extraction cache: `%LOCALAPPDATA%\BandoriPetLite\cache\<archive-stem>\<costume>\`.
//!
//! Neocari's loaders are path based, so a compressed costume has to exist on disk
//! before it can be rendered. Extraction is guarded against path traversal and
//! symlinks, and the cache keeps the eight most recently used costumes.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use pet_config::ModelFormat;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::virtual_path::{normalize_member, ModelPath};

/// Default number of costumes kept on disk (spec §2.2).
pub const DEFAULT_CAPACITY: usize = 8;

const STAMP_FILE: &str = ".bandori_cache.json";
const LRU_FILE: &str = ".lru.json";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CacheError {
    /// Invalid `archive::member` reference.
    #[error("invalid model reference: {0}")]
    Path(String),
    /// Archive operations failed.
    #[error("archive io error: {0}")]
    Io(String),
    /// The requested member does not exist in the archive.
    #[error("member {member} not found in {archive}")]
    MissingMember {
        /// Archive path.
        archive: String,
        /// Member path.
        member: String,
    },
    /// zstd decode failure.
    #[error("zstd error: {0}")]
    Zstd(String),
    /// Tar parse failure.
    #[error("tar error: {0}")]
    Tar(String),
}

/// A costume that exists on disk and can be handed to Neocari.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    /// Absolute path to `model.json` / `*.model3.json`.
    pub model_path: PathBuf,
    /// Costume directory on disk.
    pub costume_dir: PathBuf,
    /// Detected container format.
    pub format: ModelFormat,
}

/// Extracting cache for `.zst` model archives.
#[derive(Debug, Clone)]
pub struct ModelCache {
    cache_root: PathBuf,
    models_root: PathBuf,
    capacity: usize,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct LruState {
    #[serde(default)]
    entries: BTreeMap<String, u64>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Stamp {
    archive_size: u64,
    archive_mtime_ns: u128,
    costume: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PortraitStamp {
    archive: (u64, u128),
    character: String,
    candidate: Option<usize>,
}

impl ModelCache {
    /// Creates a cache rooted at `cache_root`, resolving archives under `models_root`.
    pub fn new(cache_root: impl Into<PathBuf>, models_root: impl Into<PathBuf>) -> Self {
        Self {
            cache_root: cache_root.into(),
            models_root: models_root.into(),
            capacity: DEFAULT_CAPACITY,
        }
    }

    /// Overrides the LRU capacity (used by tests and by the advanced config).
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity;
        self
    }

    /// Cache root directory.
    pub fn cache_root(&self) -> &Path {
        &self.cache_root
    }

    /// Resolves the archive part of a virtual path.
    ///
    /// `config.json` stores `models/<archive>.zst` relative to the installation
    /// root, while `models_root` already points at `…/models`, so the leading
    /// `models/` segment is stripped before joining.
    fn archive_path(&self, model_path: &ModelPath) -> PathBuf {
        let raw = PathBuf::from(model_path.archive.replace('\\', "/"));
        if raw.is_absolute() {
            return raw;
        }
        if raw.starts_with(crate::collection::REVUE_DIR) {
            // Never fall back to a same-named base archive when the DLC is missing.
            return self.models_root.with_file_name(raw);
        }
        let relative = model_path
            .archive
            .replace('\\', "/")
            .strip_prefix("models/")
            .map(|rest| rest.to_owned())
            .unwrap_or_else(|| model_path.archive.clone());
        let candidate = self.models_root.join(&relative);
        if candidate.exists() {
            return candidate;
        }
        if let Some(name) = raw.file_name() {
            let fallback = self.models_root.join(name);
            if fallback.exists() {
                return fallback;
            }
        }
        candidate
    }

    /// Makes sure the costume behind `spec` is unpacked and returns its model path.
    pub fn resolve(&self, spec: &str) -> Result<ResolvedModel, CacheError> {
        let model_path =
            ModelPath::parse(spec).map_err(|error| CacheError::Path(error.to_string()))?;
        let costume = model_path
            .costume()
            .ok_or_else(|| CacheError::Path(spec.to_owned()))?;
        let archive = self.archive_path(&model_path);
        if !archive.exists() {
            return Err(CacheError::Io(format!(
                "archive not found: {}",
                archive.display()
            )));
        }
        let stem = crate::collection::archive_key(&archive)
            .ok_or_else(|| CacheError::Path(spec.to_owned()))?;
        let (size, mtime_ns) = archive_stamp(&archive)?;
        let target_dir = self.cache_root.join(stem).join(costume);

        let stamp_path = target_dir.join(STAMP_FILE);
        let expected = Stamp {
            archive_size: size,
            archive_mtime_ns: mtime_ns,
            costume: costume.to_owned(),
        };
        let current = read_json::<Stamp>(&stamp_path);
        let needs_extract = current.as_ref() != Some(&expected) || !target_dir.is_dir();

        if needs_extract {
            debug!(
                archive = %archive.display(),
                costume,
                "extracting costume into cache"
            );
            let started = std::time::Instant::now();
            self.extract_prefix(
                &archive,
                &format!("{costume}/"),
                &self.cache_root.join(stem),
            )?;
            write_json(&stamp_path, &expected)?;
            info!(
                costume,
                archive = %stem,
                ms = started.elapsed().as_millis(),
                "costume extracted"
            );
        }

        self.touch(&format!("{stem}/{costume}"));
        let model_path = target_dir.join(
            model_path
                .member
                .split_once('/')
                .map(|(_, file)| file)
                .unwrap_or("model.json"),
        );
        if !model_path.exists() {
            return Err(CacheError::MissingMember {
                archive: model_path.display().to_string(),
                member: model_path.display().to_string(),
            });
        }
        let format = if model_path
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".model3.json")
        {
            ModelFormat::Moc3
        } else {
            ModelFormat::Moc
        };

        if needs_extract {
            self.prune(Some(&format!("{stem}/{costume}")));
        }

        Ok(ResolvedModel {
            model_path,
            costume_dir: target_dir,
            format,
        })
    }

    /// Extracts a single member (for example `character.png`) and returns its path.
    pub fn extract_member(&self, spec: &str) -> Result<PathBuf, CacheError> {
        let model_path =
            ModelPath::parse(spec).map_err(|error| CacheError::Path(error.to_string()))?;
        let archive = self.archive_path(&model_path);
        let stem = crate::collection::archive_key(&archive)
            .ok_or_else(|| CacheError::Path(spec.to_owned()))?;
        let target = self.cache_root.join(stem).join(&model_path.member);
        let (size, mtime_ns) = archive_stamp(&archive)?;
        let stamp_path = target.with_extension("member-stamp.json");
        let expected = Stamp {
            archive_size: size,
            archive_mtime_ns: mtime_ns,
            costume: model_path.member.clone(),
        };
        if target.exists() && read_json::<Stamp>(&stamp_path).as_ref() == Some(&expected) {
            return Ok(target);
        }
        self.extract_prefix(&archive, &model_path.member, &self.cache_root.join(stem))?;
        if !target.exists() {
            return Err(CacheError::MissingMember {
                archive: archive.display().to_string(),
                member: model_path.member,
            });
        }
        write_json(&stamp_path, &expected)?;
        Ok(target)
    }

    /// Finds a character portrait in one archive pass, caching both hits and
    /// misses until the archive size or modification time changes.
    pub fn extract_portrait(
        &self,
        archive: &Path,
        character: &str,
    ) -> Result<Option<PathBuf>, CacheError> {
        let archive = self.models_root.join(archive);
        let name = crate::collection::archive_key(&archive)
            .ok_or_else(|| CacheError::Path(archive.display().to_string()))?;
        let directory = self.cache_root.join(format!("{name}.zst"));
        let stamp_path = directory.join(".portrait.json");
        let stamp = archive_stamp(&archive)?;
        let character =
            normalize_member(character).map_err(|error| CacheError::Path(error.to_string()))?;
        let candidates = [
            "character.png".to_owned(),
            format!("{character}/character.png"),
            "character.jpg".to_owned(),
            format!("{character}/character.jpg"),
            "character.webp".to_owned(),
            format!("{character}/character.webp"),
        ];
        if let Some(cached) = read_json::<PortraitStamp>(&stamp_path) {
            if cached.archive == stamp && cached.character == character {
                match cached.candidate {
                    None => return Ok(None),
                    Some(index) => {
                        if let Some(path) = candidates
                            .get(index)
                            .map(|name| directory.join(name))
                            .filter(|path| path.is_file())
                        {
                            return Ok(Some(path));
                        }
                    }
                }
            }
        }

        let mut tar = open_archive(&archive)?;
        let mut best = None;
        let entries = tar
            .entries()
            .map_err(|error| CacheError::Tar(error.to_string()))?;
        for entry in entries {
            let mut entry = entry.map_err(|error| CacheError::Tar(error.to_string()))?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path = entry
                .path()
                .map_err(|error| CacheError::Tar(error.to_string()))?;
            let raw = path.to_string_lossy();
            if !matches!(
                raw.rsplit(['/', '\\']).next(),
                Some("character.png" | "character.jpg" | "character.webp")
            ) {
                continue;
            }
            let Ok(member) = normalize_member(&raw) else {
                continue;
            };
            let Some(rank) = candidates.iter().position(|candidate| candidate == &member) else {
                continue;
            };
            // Duplicate member paths have tar extraction semantics: the last
            // regular file wins. Keep decoding after the first top-ranked hit.
            if best.as_ref().is_some_and(|(index, _, _)| *index < rank) {
                continue;
            }
            let target = directory.join(&candidates[rank]);
            let file = copy_to_temp(&mut entry, &target)?;
            best = Some((rank, target, file));
        }
        let candidate = best.as_ref().map(|(index, _, _)| *index);
        let path = if let Some((_, target, file)) = best {
            persist_member(file, &target)?;
            Some(target)
        } else {
            None
        };
        write_json(
            &stamp_path,
            &PortraitStamp {
                archive: stamp,
                character,
                candidate,
            },
        )?;
        Ok(path)
    }

    /// Extracts every member whose path equals or starts with `prefix`.
    fn extract_prefix(
        &self,
        archive_path: &Path,
        prefix: &str,
        destination: &Path,
    ) -> Result<(), CacheError> {
        let prefix =
            normalize_member(prefix).map_err(|error| CacheError::Path(error.to_string()))?;
        let mut tar = open_archive(archive_path)?;
        let entries = tar
            .entries()
            .map_err(|error| CacheError::Tar(error.to_string()))?;

        let mut extracted = 0usize;
        for entry in entries {
            let mut entry = entry.map_err(|error| CacheError::Tar(error.to_string()))?;
            let raw_path = entry
                .path()
                .map_err(|error| CacheError::Tar(error.to_string()))?
                .to_string_lossy()
                .replace('\\', "/");
            if !member_matches(&raw_path, &prefix) {
                continue;
            }
            if !entry.header().entry_type().is_file() {
                // Directories are recreated implicitly; symlinks are refused.
                continue;
            }
            let relative =
                normalize_member(&raw_path).map_err(|error| CacheError::Path(error.to_string()))?;
            let relative_path = PathBuf::from(relative);
            if relative_path.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            }) {
                continue;
            }
            let destination_path = destination.join(&relative_path);
            if !destination_path.starts_with(destination) {
                continue;
            }
            // Stream large atlases and model binaries with bounded memory. Only
            // publish a complete member, including when replacing a cached file.
            let file = copy_to_temp(&mut entry, &destination_path)?;
            persist_member(file, &destination_path)?;
            extracted += 1;
        }

        if extracted == 0 {
            return Err(CacheError::MissingMember {
                archive: archive_path.display().to_string(),
                member: prefix,
            });
        }
        Ok(())
    }

    fn lru_path(&self) -> PathBuf {
        self.cache_root.join(LRU_FILE)
    }

    fn read_lru(&self) -> LruState {
        fs::read_to_string(self.lru_path())
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    fn touch(&self, key: &str) {
        let mut state = self.read_lru();
        state.entries.insert(key.to_owned(), now_secs());
        if let Err(error) = write_json(&self.lru_path(), &state) {
            warn!(%error, "failed to update model cache LRU");
        }
    }

    /// Drops the least recently used costumes, keeping `capacity` of them.
    ///
    /// `keep` is never evicted (the costume that is currently on screen).
    pub fn prune(&self, keep: Option<&str>) {
        if self.capacity == 0 {
            return;
        }
        let mut state = self.read_lru();
        let mut entries: Vec<(String, u64)> = state.entries.clone().into_iter().collect();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.1));

        let mut kept = 0usize;
        let mut evicted = Vec::new();
        for (key, _) in entries {
            let is_keep = keep == Some(key.as_str());
            if is_keep || kept < self.capacity {
                kept += 1;
                continue;
            }
            evicted.push(key);
        }

        for key in evicted {
            let directory = self
                .cache_root
                .join(key.replace('/', std::path::MAIN_SEPARATOR_STR));
            if directory.starts_with(&self.cache_root) {
                debug!(key = %key, "evicting cached costume");
                let _ = fs::remove_dir_all(&directory);
            }
            state.entries.remove(&key);
        }
        if let Err(error) = write_json(&self.lru_path(), &state) {
            warn!(%error, "failed to persist model cache LRU");
        }
    }

    /// Total bytes currently used by the cache (for the About page).
    pub fn size_on_disk(&self) -> u64 {
        fn walk(path: &Path) -> u64 {
            let Ok(entries) = fs::read_dir(path) else {
                return 0;
            };
            entries
                .flatten()
                .map(|entry| match entry.metadata() {
                    Ok(meta) if meta.is_dir() => walk(&entry.path()),
                    Ok(meta) => meta.len(),
                    Err(_) => 0,
                })
                .sum()
        }
        walk(&self.cache_root)
    }
}

fn member_matches(raw_path: &str, prefix: &str) -> bool {
    if raw_path == prefix {
        return true;
    }
    raw_path
        .strip_prefix(prefix)
        .map(|rest| rest.starts_with('/') || prefix.ends_with('/'))
        .unwrap_or(false)
}

fn archive_stamp(archive: &Path) -> Result<(u64, u128), CacheError> {
    let metadata = fs::metadata(archive)
        .map_err(|error| CacheError::Io(format!("{}: {error}", archive.display())))?;
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    Ok((metadata.len(), mtime))
}

fn open_archive(path: &Path) -> Result<tar::Archive<impl Read>, CacheError> {
    let file = fs::File::open(path)
        .map_err(|error| CacheError::Io(format!("{}: {error}", path.display())))?;
    let decoder = zstd::stream::read::Decoder::new(file)
        .map_err(|error| CacheError::Zstd(error.to_string()))?;
    Ok(tar::Archive::new(decoder))
}

fn copy_to_temp(
    entry: &mut tar::Entry<'_, impl Read>,
    target: &Path,
) -> Result<tempfile::NamedTempFile, CacheError> {
    let parent = target.parent().expect("member has a filename");
    fs::create_dir_all(parent)
        .map_err(|error| CacheError::Io(format!("{}: {error}", parent.display())))?;
    let mut file = tempfile::NamedTempFile::new_in(parent)
        .map_err(|error| CacheError::Io(format!("{}: {error}", parent.display())))?;
    let written = io::copy(entry, file.as_file_mut())
        .map_err(|error| CacheError::Io(format!("{}: {error}", target.display())))?;
    if written != entry.size() {
        return Err(CacheError::Tar(format!(
            "truncated member {}",
            target.display()
        )));
    }
    Ok(file)
}

fn persist_member(file: tempfile::NamedTempFile, target: &Path) -> Result<(), CacheError> {
    file.persist(target)
        .map_err(|error| CacheError::Io(format!("{}: {error}", target.display())))?;
    Ok(())
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), CacheError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| CacheError::Io(format!("{}: {error}", parent.display())))?;
    }
    let bytes =
        serde_json::to_vec_pretty(value).map_err(|error| CacheError::Io(error.to_string()))?;
    fs::write(path, bytes).map_err(|error| CacheError::Io(format!("{}: {error}", path.display())))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Reads a file from inside an archive without extracting it (used for
/// `character.png` thumbnails when only the bytes are needed).
pub fn read_member_bytes<R: Read + Seek>(
    tar: &mut tar::Archive<R>,
    member: &str,
) -> Result<Option<Vec<u8>>, CacheError> {
    let member = normalize_member(member).map_err(|error| CacheError::Path(error.to_string()))?;
    let entries = tar
        .entries()
        .map_err(|error| CacheError::Tar(error.to_string()))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| CacheError::Tar(error.to_string()))?;
        let path = entry
            .path()
            .map_err(|error| CacheError::Tar(error.to_string()))?
            .to_string_lossy()
            .replace('\\', "/");
        if path != member {
            continue;
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|error| CacheError::Io(error.to_string()))?;
        return Ok(Some(bytes));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ARCHIVE_INDEX_MEMBER;

    fn build_archive(dir: &Path, stem: &str, members: &[(&str, &str)]) -> PathBuf {
        let archive_path = dir.join(format!("{stem}.zst"));
        let file = fs::File::create(&archive_path).unwrap();
        let encoder = zstd::stream::write::Encoder::new(file, 3).unwrap();
        let mut builder = tar::Builder::new(encoder);
        let index = format!(
            "{{\"files\":[{}]}}",
            members
                .iter()
                .map(|(name, _)| format!("\"{name}\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut header = tar::Header::new_gnu();
        header.set_size(index.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, ARCHIVE_INDEX_MEMBER, index.as_bytes())
            .unwrap();
        for (name, contents) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, *name, contents.as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
        archive_path
    }

    #[test]
    fn portrait_preference_survives_tar_order_and_invalidates_cached_hits_and_misses() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir(&models).unwrap();
        let cache = ModelCache::new(dir.path().join("portraits"), &models);
        let archive = build_archive(
            &models,
            "kasumi",
            &[
                ("kasumi/character.webp", "nested webp"),
                ("character.jpg", "root jpg"),
                ("kasumi/character.png", "nested png"),
                ("character.png", "first root png"),
                ("character.png", "last root png"),
            ],
        );
        let lookup = || cache.extract_portrait(&archive, "kasumi").unwrap();
        let picture = lookup().unwrap();
        assert_eq!(fs::read(&picture).unwrap(), b"last root png");
        assert_eq!(lookup().unwrap(), picture);
        fs::remove_file(&picture).unwrap();
        assert_eq!(fs::read(lookup().unwrap()).unwrap(), b"last root png");

        build_archive(
            &models,
            "kasumi",
            &[
                ("character.jpg", "jpg"),
                ("kasumi/character.png", "preferred nested png"),
            ],
        );
        assert_eq!(
            fs::read(lookup().unwrap()).unwrap(),
            b"preferred nested png"
        );

        build_archive(
            &models,
            "kasumi",
            &[("other/character.png", "other character")],
        );
        assert_eq!(lookup(), None);
        assert_eq!(lookup(), None);
        build_archive(
            &models,
            "kasumi",
            &[("character.webp", "new portrait after a miss")],
        );
        assert_eq!(
            fs::read(lookup().unwrap()).unwrap(),
            b"new portrait after a miss"
        );
        assert!(cache.extract_portrait(&archive, "../outside").is_err());
    }

    #[test]
    fn extracted_portraits_refresh_after_package_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir_all(&models).unwrap();
        build_archive(&models, "kasumi", &[("character.png", "old")]);
        let cache = ModelCache::new(dir.path().join("portraits"), &models);
        let spec = "models/kasumi.zst::character.png";
        // extract_member accepts a fully resolved archive path from the picker.
        let spec = spec.replace(
            "models/kasumi.zst",
            &models.join("kasumi.zst").to_string_lossy(),
        );
        let portrait = cache.extract_member(&spec).unwrap();
        assert_eq!(fs::read_to_string(&portrait).unwrap(), "old");
        build_archive(
            &models,
            "kasumi",
            &[("character.png", "new portrait contents")],
        );
        cache.extract_member(&spec).unwrap();
        assert_eq!(
            fs::read_to_string(portrait).unwrap(),
            "new portrait contents"
        );
    }

    #[test]
    fn resolves_and_reuses_extracted_costume() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir_all(&models).unwrap();
        build_archive(
            &models,
            "kasumi",
            &[
                ("live_default/model.json", "{\"model\":\"data/model.moc\"}"),
                ("live_default/data/model.moc", "MOC"),
                ("other/model.json", "{}"),
            ],
        );
        let cache = ModelCache::new(dir.path().join("cache"), &models);
        let spec = "models/kasumi.zst::live_default/model.json";
        let resolved = cache.resolve(spec).unwrap();
        assert_eq!(resolved.format, ModelFormat::Moc);
        assert!(resolved.model_path.exists());
        assert!(resolved.costume_dir.join("data/model.moc").exists());
        assert!(
            !cache.cache_root().join("kasumi").join("other").exists(),
            "only the requested costume is extracted"
        );

        let again = cache.resolve(spec).unwrap();
        assert_eq!(again.model_path, resolved.model_path);
    }

    #[test]
    fn stale_cache_is_reextracted_when_archive_changes() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir_all(&models).unwrap();
        let archive = build_archive(
            &models,
            "kasumi",
            &[("live_default/model.json", "{\"v\":1}")],
        );
        let cache = ModelCache::new(dir.path().join("cache"), &models);
        let spec = "models/kasumi.zst::live_default/model.json";
        let resolved = cache.resolve(spec).unwrap();
        assert_eq!(
            fs::read_to_string(&resolved.model_path).unwrap(),
            "{\"v\":1}"
        );

        // Rewrite the archive with different content and a different size.
        fs::remove_file(&archive).unwrap();
        build_archive(
            &models,
            "kasumi",
            &[("live_default/model.json", "{\"v\":2,\"pad\":true}")],
        );
        let resolved = cache.resolve(spec).unwrap();
        assert!(fs::read_to_string(&resolved.model_path)
            .unwrap()
            .contains("\"v\":2"));
    }

    #[test]
    fn truncated_member_preserves_previous_file_during_streaming() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir(&models).unwrap();
        let archive = build_archive(&models, "kasumi", &[("casual/model.json", "previous")]);
        let cache = ModelCache::new(dir.path().join("cache"), &models);
        let spec = "models/kasumi.zst::casual/model.json";
        let previous = cache.resolve(spec).unwrap();

        let mut header = tar::Header::new_gnu();
        header.set_size(256 * 1024);
        header.set_mode(0o644);
        header.set_path("casual/model.json").unwrap();
        header.set_cksum();
        let mut truncated = header.as_bytes().to_vec();
        truncated.resize(512 + 128 * 1024, b'x');
        let compressed = zstd::stream::encode_all(truncated.as_slice(), 1).unwrap();
        fs::write(archive, compressed).unwrap();

        assert!(cache.resolve(spec).is_err());
        assert_eq!(fs::read(previous.model_path).unwrap(), b"previous");
    }

    #[test]
    fn extraction_refuses_traversal_members() {
        // `tar` itself refuses to *write* `..` members, so the guard is exercised
        // through the spec parser: a traversal path never reaches extraction.
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir_all(&models).unwrap();
        build_archive(&models, "evil", &[("evil/model.json", "{}")]);
        let cache = ModelCache::new(dir.path().join("cache"), &models);
        let result = cache.resolve("models/evil.zst::evil/../../pwned.txt");
        assert!(matches!(result, Err(CacheError::Path(_))), "{result:?}");
        assert!(!dir.path().join("cache").join("pwned.txt").exists());
        assert!(!dir.path().join("pwned.txt").exists());
    }

    #[test]
    fn absolute_archive_paths_are_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir_all(&models).unwrap();
        let archive = build_archive(&models, "kasumi", &[("live_default/model.json", "{}")]);
        let cache = ModelCache::new(dir.path().join("cache"), &models);
        let spec = format!("{}::live_default/model.json", archive.display());
        let resolved = cache.resolve(&spec).unwrap();
        assert!(resolved.model_path.exists());
    }
    #[test]
    fn lru_keeps_only_capacity_directories() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        fs::create_dir_all(&models).unwrap();
        let cache = ModelCache::new(dir.path().join("cache"), &models).with_capacity(2);
        for index in 0..4 {
            let key = format!("kasumi/live_{index}");
            let directory = cache
                .cache_root()
                .join("kasumi")
                .join(format!("live_{index}"));
            fs::create_dir_all(&directory).unwrap();
            cache.touch(&key);
        }
        cache.prune(None);
        let remaining = fs::read_dir(cache.cache_root().join("kasumi"))
            .unwrap()
            .flatten()
            .count();
        assert_eq!(remaining, 2);
    }
}
