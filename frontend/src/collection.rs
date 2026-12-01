use crate::config::Config;
use crate::screenshot;
use anyhow::{anyhow, bail, Context, Result};
use image::{ImageDecoder, ImageReader};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

const COLLECTION_VERSION: u32 = 1;
const MAX_IMPORT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 8192;
const MAX_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rating {
    Ec,
    E,
    E10Plus,
    T,
    M,
    Ao,
}

impl Rating {
    pub const ALL: [Self; 6] = [Self::Ec, Self::E, Self::E10Plus, Self::T, Self::M, Self::Ao];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ec => "eC — Early Childhood",
            Self::E => "E — Everyone",
            Self::E10Plus => "E10+ — Everyone 10+",
            Self::T => "T — Teen",
            Self::M => "M — Mature",
            Self::Ao => "AO — Adults Only",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Ec => "eC",
            Self::E => "E",
            Self::E10Plus => "E10+",
            Self::T => "T",
            Self::M => "M",
            Self::Ao => "AO",
        }
    }

    pub fn image_bytes(self) -> &'static [u8] {
        match self {
            Self::Ec => include_bytes!("../assets/ratings/ec.png"),
            Self::E => include_bytes!("../assets/ratings/e.png"),
            Self::E10Plus => include_bytes!("../assets/ratings/e10plus.png"),
            Self::T => include_bytes!("../assets/ratings/t.png"),
            Self::M => include_bytes!("../assets/ratings/m.png"),
            Self::Ao => include_bytes!("../assets/ratings/ao.png"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GameEntry {
    pub id: String,
    pub path: String,
    pub title: String,
    pub release_date: String,
    pub description: String,
    pub rating: Option<Rating>,
    pub box_art: Option<PathBuf>,
    pub screenshots: Vec<PathBuf>,
    pub last_played: Option<i64>,
    pub play_count: u64,
}

impl GameEntry {
    pub fn new(path: &Path) -> Self {
        let normalized = normalize_path(path);
        let title = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| "Untitled game".to_string());
        Self {
            id: stable_id(&normalized),
            path: normalized,
            title,
            release_date: String::new(),
            description: String::new(),
            rating: None,
            box_art: None,
            screenshots: Vec::new(),
            last_played: None,
            play_count: 0,
        }
    }

    pub fn is_available(&self) -> bool {
        Path::new(&self.path).exists()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CollectionFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    history_migrated: bool,
    #[serde(default)]
    games: Vec<GameEntry>,
}

#[derive(Clone, Debug)]
pub struct ScreenshotGame {
    pub id: String,
    pub path: String,
    pub title: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollectionImportKind {
    BoxArt,
    Screenshot,
    ScreenshotAsBoxArt,
}

#[derive(Clone, Debug)]
pub enum CollectionJob {
    Import {
        id: String,
        kind: CollectionImportKind,
        source: PathBuf,
        generation: u64,
    },
    DecodeTexture {
        key: String,
        path: PathBuf,
        max_size: [u32; 2],
        token: u64,
    },
    DiscoverScreenshots {
        entries: Vec<ScreenshotGame>,
        directory: PathBuf,
    },
    Quit,
}

#[derive(Debug)]
pub enum CollectionResult {
    Import {
        id: String,
        kind: CollectionImportKind,
        result: Result<PathBuf>,
        generation: u64,
    },
    Texture {
        key: String,
        result: Result<image::RgbaImage>,
        token: u64,
    },
    Screenshots {
        result: Result<Vec<(String, Vec<PathBuf>)>>,
    },
}

/// Performs image decoding, resizing, file writes and screenshot-directory
/// scanning away from the egui thread. Metadata remains owned by `Collection`
/// on the UI thread and is saved after a worker job succeeds.
pub struct CollectionWorker {
    tx: Sender<CollectionJob>,
    events: Receiver<CollectionResult>,
    shutdown: Arc<AtomicBool>,
    texture_requests: Arc<Mutex<HashMap<String, u64>>>,
    next_texture_request: AtomicU64,
    join: Option<JoinHandle<()>>,
}

impl CollectionWorker {
    pub fn spawn(root: PathBuf) -> Self {
        let (tx, jobs) = mpsc::channel::<CollectionJob>();
        let (event_tx, events) = mpsc::channel::<CollectionResult>();
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker_shutdown = shutdown.clone();
        let texture_requests = Arc::new(Mutex::new(HashMap::new()));
        let worker_texture_requests = texture_requests.clone();
        let join = thread::Builder::new()
            .name("tsunderestation-collection".to_string())
            .spawn(move || {
                while let Ok(job) = jobs.recv() {
                    if worker_shutdown.load(Ordering::Relaxed) || matches!(job, CollectionJob::Quit)
                    {
                        break;
                    }
                    if let CollectionJob::DecodeTexture { key, token, .. } = &job {
                        let current = worker_texture_requests
                            .lock()
                            .ok()
                            .and_then(|requests| requests.get(key).copied())
                            == Some(*token);
                        if !current {
                            continue;
                        }
                    }
                    let result = match job {
                        CollectionJob::Import {
                            id,
                            kind,
                            source,
                            generation,
                        } => {
                            let result = match kind {
                                CollectionImportKind::BoxArt
                                | CollectionImportKind::ScreenshotAsBoxArt => {
                                    write_box_art(&root, &id, &source)
                                }
                                CollectionImportKind::Screenshot => {
                                    write_screenshot(&root, &id, &source)
                                }
                            };
                            CollectionResult::Import {
                                id,
                                kind,
                                result,
                                generation,
                            }
                        }
                        CollectionJob::DecodeTexture {
                            key,
                            path,
                            max_size,
                            token,
                        } => CollectionResult::Texture {
                            key,
                            result: load_image(&path)
                                .map(|image| image.thumbnail(max_size[0], max_size[1]).to_rgba8()),
                            token,
                        },
                        CollectionJob::DiscoverScreenshots { entries, directory } => {
                            CollectionResult::Screenshots {
                                result: match_screenshots(&entries, &directory),
                            }
                        }
                        CollectionJob::Quit => unreachable!(),
                    };
                    if event_tx.send(result).is_err() {
                        break;
                    }
                }
            })
            .expect("spawning collection worker thread");
        Self {
            tx,
            events,
            shutdown,
            texture_requests,
            next_texture_request: AtomicU64::new(1),
            join: Some(join),
        }
    }

    pub fn register_texture(&self, key: String, path: PathBuf, max_size: [u32; 2]) -> Option<u64> {
        let token = self.next_texture_request.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut requests) = self.texture_requests.lock() {
            requests.insert(key.clone(), token);
        }
        if self.send(CollectionJob::DecodeTexture {
            key: key.clone(),
            path,
            max_size,
            token,
        }) {
            Some(token)
        } else {
            self.cancel_texture_request(&key, token);
            None
        }
    }

    pub fn cancel_texture(&self, key: &str) {
        self.texture_requests
            .lock()
            .ok()
            .map(|mut requests| requests.remove(key));
    }

    pub fn cancel_all_textures(&self) {
        if let Ok(mut requests) = self.texture_requests.lock() {
            requests.clear();
        }
    }

    fn cancel_texture_request(&self, key: &str, token: u64) {
        if let Ok(mut requests) = self.texture_requests.lock() {
            if requests.get(key) == Some(&token) {
                requests.remove(key);
            }
        }
    }

    pub fn send(&self, job: CollectionJob) -> bool {
        self.tx.send(job).is_ok()
    }

    pub fn try_recv_events(&self) -> Vec<CollectionResult> {
        let mut out = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            out.push(event);
        }
        out
    }
}

impl Drop for CollectionWorker {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = self.tx.send(CollectionJob::Quit);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[derive(Debug)]
pub struct Collection {
    root: PathBuf,
    entries: Vec<GameEntry>,
    history_migrated: bool,
}

impl Collection {
    pub fn empty(root: PathBuf) -> Self {
        Self {
            root,
            entries: Vec::new(),
            history_migrated: true,
        }
    }

    pub fn load(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root)
            .with_context(|| format!("creating collection directory {}", root.display()))?;
        let path = root.join("collection.toml");
        let mut history_migrated = false;
        let mut entries = match fs::read_to_string(&path) {
            Ok(text) => match toml::from_str::<CollectionFile>(&text) {
                Ok(file) => {
                    history_migrated = file.history_migrated;
                    file.games
                }
                Err(error) => {
                    quarantine_collection(&path);
                    log::warn!(
                        "Could not parse {}: {error}; using an empty collection",
                        path.display()
                    );
                    Vec::new()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                quarantine_collection(&path);
                log::warn!(
                    "Could not read {}: {error}; using an empty collection",
                    path.display()
                );
                Vec::new()
            }
        };
        let mut seen = HashSet::new();
        entries.retain(|entry| seen.insert(entry.id.clone()));
        entries.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.path.cmp(&b.path))
        });
        Ok(Self {
            root,
            entries,
            history_migrated,
        })
    }

    pub fn entries(&self) -> &[GameEntry] {
        &self.entries
    }

    pub fn screenshot_games(&self) -> Vec<ScreenshotGame> {
        self.entries
            .iter()
            .map(|entry| ScreenshotGame {
                id: entry.id.clone(),
                path: entry.path.clone(),
                title: entry.title.clone(),
            })
            .collect()
    }

    pub fn entry(&self, id: &str) -> Option<&GameEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    pub fn entry_mut(&mut self, id: &str) -> Option<&mut GameEntry> {
        self.entries.iter_mut().find(|entry| entry.id == id)
    }

    pub fn save(&self) -> Result<()> {
        fs::create_dir_all(&self.root)
            .with_context(|| format!("creating collection directory {}", self.root.display()))?;
        let path = self.root.join("collection.toml");
        let temp = self
            .root
            .join(format!(".collection.toml.{}.tmp", std::process::id()));
        let file = CollectionFile {
            version: COLLECTION_VERSION,
            history_migrated: self.history_migrated,
            games: self.entries.clone(),
        };
        let text = toml::to_string_pretty(&file).context("serializing collection")?;
        fs::write(&temp, text).with_context(|| format!("writing collection {}", temp.display()))?;
        fs::rename(&temp, &path)
            .with_context(|| format!("replacing collection {}", path.display()))?;
        Ok(())
    }

    pub fn add_game(&mut self, path: &Path) -> Result<bool> {
        if !self.insert_game(path) {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    fn insert_game(&mut self, path: &Path) -> bool {
        let entry = GameEntry::new(path);
        if self.entries.iter().any(|game| game.id == entry.id) {
            return false;
        }
        self.entries.push(entry);
        self.sort();
        true
    }

    pub fn id_for_path(&self, path: &Path) -> String {
        GameEntry::new(path).id
    }

    pub fn record_played(&mut self, path: &Path) -> Result<bool> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let candidate = GameEntry::new(path);
        if let Some(entry) = self.entries.iter_mut().find(|game| game.id == candidate.id) {
            entry.last_played = Some(now);
            entry.play_count = entry.play_count.saturating_add(1);
        } else {
            let mut entry = candidate;
            entry.last_played = Some(now);
            entry.play_count = 1;
            self.entries.push(entry);
            self.sort();
        }
        self.save()?;
        Ok(true)
    }

    pub fn migrate_from_config(&mut self, config: &Config) -> Result<bool> {
        if self.history_migrated {
            return Ok(false);
        }
        let mut changed = false;
        if !config.last_game.trim().is_empty() {
            changed |= self.insert_game(Path::new(&config.last_game));
        }
        for game in config.recent_games.iter().take(10) {
            if !game.trim().is_empty() {
                changed |= self.insert_game(Path::new(game));
            }
        }
        // Persist the marker even when the history was empty. Otherwise a game
        // selected but never booted could be imported on a later launch.
        self.history_migrated = true;
        self.save()?;
        Ok(changed)
    }

    pub fn attach_screenshot(&mut self, game_path: &Path, screenshot: &Path) -> Result<bool> {
        let id = GameEntry::new(game_path).id;
        let Some(entry) = self.entry_mut(&id) else {
            return Ok(false);
        };
        if entry.screenshots.iter().any(|path| path == screenshot) {
            return Ok(false);
        }
        entry.screenshots.push(screenshot.to_path_buf());
        self.save()?;
        Ok(true)
    }

    pub fn apply_screenshot_matches(&mut self, matches: &[(String, Vec<PathBuf>)]) -> Result<bool> {
        let mut changed = false;
        for (id, candidates) in matches {
            let Some(entry) = self.entry_mut(id) else {
                continue;
            };
            for path in candidates {
                if screenshot_matches_entry(entry, path) && !entry.screenshots.contains(path) {
                    entry.screenshots.push(path.clone());
                    changed = true;
                }
            }
        }
        if changed {
            self.save()?;
        }
        Ok(changed)
    }

    #[cfg(test)]
    pub fn discover_screenshots(&mut self, directory: &Path) -> Result<bool> {
        let matches = match_screenshots(&self.screenshot_games(), directory)?;
        self.apply_screenshot_matches(&matches)
    }

    pub fn set_box_art(&mut self, id: &str, path: PathBuf) -> Result<()> {
        let entry = self
            .entry_mut(id)
            .ok_or_else(|| anyhow!("collection entry no longer exists"))?;
        entry.box_art = Some(path);
        self.save()
    }

    pub fn add_screenshot(&mut self, id: &str, path: PathBuf) -> Result<bool> {
        let entry = self
            .entry_mut(id)
            .ok_or_else(|| anyhow!("collection entry no longer exists"))?;
        if entry.screenshots.contains(&path) {
            return Ok(false);
        }
        entry.screenshots.push(path);
        self.save()?;
        Ok(true)
    }

    pub fn remove_box_art(&mut self, id: &str) -> Result<()> {
        let entry = self
            .entry_mut(id)
            .ok_or_else(|| anyhow!("collection entry no longer exists"))?;
        let previous = entry.box_art.take();
        self.save()?;
        if let Some(path) = previous {
            if path.starts_with(self.root.join("assets").join(id))
                && path.file_name().is_some_and(|name| name == "boxart.png")
            {
                let _ = fs::remove_file(path);
                let _ = fs::remove_file(thumbnail_path(&self.root, id, "boxart"));
            }
        }
        Ok(())
    }

    pub fn remove_screenshot(&mut self, id: &str, screenshot: &Path) -> Result<()> {
        let entry = self
            .entry_mut(id)
            .ok_or_else(|| anyhow!("collection entry no longer exists"))?;
        entry.screenshots.retain(|path| path != screenshot);
        if entry.box_art.as_deref() == Some(screenshot) {
            entry.box_art = None;
        }
        self.save()?;
        if screenshot.starts_with(self.root.join("assets").join(id)) {
            let _ = fs::remove_file(screenshot);
            if let Some(stem) = screenshot.file_stem().and_then(|stem| stem.to_str()) {
                let name = stem.strip_prefix("screenshot-").unwrap_or(stem);
                let _ = fs::remove_file(thumbnail_path(&self.root, id, &format!("shot-{name}")));
            }
        }
        Ok(())
    }

    pub fn update_entry(&mut self, entry: GameEntry) -> Result<()> {
        let index = self
            .entries
            .iter()
            .position(|game| game.id == entry.id)
            .ok_or_else(|| anyhow!("collection entry no longer exists"))?;
        self.entries[index] = entry;
        self.sort();
        self.save()
    }

    pub fn artwork_for(&self, entry: &GameEntry) -> Option<PathBuf> {
        entry
            .box_art
            .as_ref()
            .filter(|path| path.exists())
            .cloned()
            .or_else(|| self.thumbnail_for(entry))
    }

    pub fn box_art_for(&self, entry: &GameEntry) -> Option<PathBuf> {
        entry
            .box_art
            .as_ref()
            .filter(|path| path.exists())
            .cloned()
            .or_else(|| {
                let art = entry.box_art.as_ref()?;
                if !art.starts_with(&self.root) {
                    return None;
                }
                let thumbnail = thumbnail_path(&self.root, &entry.id, "boxart");
                thumbnail.exists().then_some(thumbnail)
            })
    }

    pub fn thumbnail_for(&self, entry: &GameEntry) -> Option<PathBuf> {
        if let Some(art) = self.box_art_for(entry) {
            return Some(art);
        }
        entry
            .screenshots
            .iter()
            .find(|path| path.exists())
            .and_then(|path| self.screenshot_thumbnail(entry, path))
    }

    pub fn screenshot_thumbnail(&self, entry: &GameEntry, screenshot: &Path) -> Option<PathBuf> {
        if !screenshot.exists() {
            return None;
        }
        if screenshot.starts_with(self.root.join("assets").join(&entry.id)) {
            let stem = screenshot.file_stem().and_then(|stem| stem.to_str())?;
            let name = stem.strip_prefix("screenshot-").unwrap_or(stem);
            let thumbnail = thumbnail_path(&self.root, &entry.id, &format!("shot-{name}"));
            if thumbnail.exists() {
                return Some(thumbnail);
            }
        }
        Some(screenshot.to_path_buf())
    }

    fn sort(&mut self) {
        self.entries.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.path.cmp(&b.path))
        });
    }
}

fn thumbnail_path(root: &Path, id: &str, name: &str) -> PathBuf {
    root.join("thumbnails").join(format!("{id}-{name}.jpg"))
}

fn asset_dir(root: &Path, id: &str) -> Result<PathBuf> {
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("invalid collection entry id");
    }
    Ok(root.join("assets").join(id))
}

fn write_box_art(root: &Path, id: &str, source: &Path) -> Result<PathBuf> {
    let image = load_image(source)?;
    let directory = asset_dir(root, id)?;
    fs::create_dir_all(&directory)
        .with_context(|| format!("creating collection assets {}", directory.display()))?;
    let original = directory.join("boxart.png");
    save_image(
        &image.thumbnail(1024, 1024),
        &original,
        image::ImageFormat::Png,
    )?;
    let thumbnail = thumbnail_path(root, id, "boxart");
    save_image(
        &image.thumbnail(384, 384),
        &thumbnail,
        image::ImageFormat::Jpeg,
    )?;
    Ok(original)
}

fn write_screenshot(root: &Path, id: &str, source: &Path) -> Result<PathBuf> {
    let image = load_image(source)?;
    let directory = asset_dir(root, id)?.join("screenshots");
    fs::create_dir_all(&directory)
        .with_context(|| format!("creating screenshot assets {}", directory.display()))?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let original = directory.join(format!("screenshot-{timestamp}.png"));
    save_image(
        &image.thumbnail(1920, 1080),
        &original,
        image::ImageFormat::Png,
    )?;
    let thumbnail = thumbnail_path(root, id, &format!("shot-{timestamp}"));
    save_image(
        &image.thumbnail(640, 360),
        &thumbnail,
        image::ImageFormat::Jpeg,
    )?;
    Ok(original)
}

fn save_image(image: &image::DynamicImage, path: &Path, format: image::ImageFormat) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating image directory {}", parent.display()))?;
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = path.with_extension(format!("{}-{}.tmp", std::process::id(), nonce));
    image
        .save_with_format(&temp, format)
        .with_context(|| format!("saving image {}", path.display()))?;
    fs::rename(&temp, path).with_context(|| format!("replacing image {}", path.display()))?;
    Ok(())
}

fn match_screenshots(
    entries: &[ScreenshotGame],
    directory: &Path,
) -> Result<Vec<(String, Vec<PathBuf>)>> {
    let Ok(read) = fs::read_dir(directory) else {
        return Ok(Vec::new());
    };
    let mut files: Vec<PathBuf> = read
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .map(|ext| ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg"))
                .unwrap_or(false)
        })
        .collect();
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));

    // Index F12's `<sanitized-name>-YYYYMMDDHHMMSS[-N].jpg` naming once,
    // rather than comparing every game with every screenshot.
    let mut by_prefix: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for file in files {
        let Some(stem) = file.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(prefix) = screenshot_prefix(stem) else {
            continue;
        };
        by_prefix.entry(prefix.to_string()).or_default().push(file);
    }

    let mut matches = Vec::new();
    for entry in entries {
        let path_stem = Path::new(&entry.path)
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut prefixes = vec![screenshot::sanitize_game_stem(&path_stem)];
        let title_prefix = screenshot::sanitize_game_stem(&entry.title);
        if !prefixes.contains(&title_prefix) {
            prefixes.push(title_prefix);
        }
        let mut candidates = Vec::new();
        for prefix in prefixes {
            let Some(files) = by_prefix.get(&prefix) else {
                continue;
            };
            for file in files {
                if !candidates.contains(file) {
                    candidates.push(file.clone());
                }
            }
        }
        if !candidates.is_empty() {
            matches.push((entry.id.clone(), candidates));
        }
    }
    Ok(matches)
}

fn screenshot_prefix(stem: &str) -> Option<&str> {
    let (head, suffix) = stem.rsplit_once('-')?;
    let is_timestamp =
        |value: &str| value.len() == 14 && value.bytes().all(|byte| byte.is_ascii_digit());
    if is_timestamp(suffix) {
        return Some(head);
    }
    if !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        let (prefix, timestamp) = head.rsplit_once('-')?;
        if is_timestamp(timestamp) {
            return Some(prefix);
        }
    }
    None
}

fn screenshot_matches_entry(entry: &GameEntry, screenshot: &Path) -> bool {
    let Some(stem) = screenshot.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    let Some(prefix) = screenshot_prefix(stem) else {
        return false;
    };
    let path_stem = Path::new(&entry.path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default();
    prefix == screenshot::sanitize_game_stem(&path_stem)
        || prefix == screenshot::sanitize_game_stem(&entry.title)
}

fn quarantine_collection(path: &Path) {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let backup = path.with_extension(format!("corrupt-{timestamp}.toml"));
    if let Err(error) = fs::rename(path, &backup) {
        log::warn!("Could not back up {}: {error}", path.display());
    } else {
        log::warn!("Moved unreadable collection to {}", backup.display());
    }
}

fn load_image(path: &Path) -> Result<image::DynamicImage> {
    let metadata =
        fs::metadata(path).with_context(|| format!("reading image metadata {}", path.display()))?;
    if metadata.len() > MAX_IMPORT_BYTES {
        bail!("image is larger than 32 MiB: {}", path.display());
    }
    let extension = path
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(extension.as_str(), "jpg" | "jpeg" | "png" | "webp") {
        bail!("unsupported image format: {}", path.display());
    }
    let reader = ImageReader::open(path)
        .with_context(|| format!("opening image {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("detecting image format {}", path.display()))?;
    let decoder = reader
        .into_decoder()
        .with_context(|| format!("reading image decoder {}", path.display()))?;
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        bail!(
            "image dimensions are invalid or too large: {}×{height}",
            width
        );
    }
    image::DynamicImage::from_decoder(decoder)
        .with_context(|| format!("decoding image {}", path.display()))
}

fn normalize_path(path: &Path) -> String {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized.to_string_lossy().into_owned()
}

/// Stable FNV-1a ID. Unlike DefaultHasher, this does not depend on Rust's
/// internal hashing implementation and remains valid across releases.
fn stable_id(value: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> GameEntry {
        GameEntry::new(Path::new(path))
    }

    #[test]
    fn corrupted_collection_falls_back_to_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("collection.toml"), b"not valid toml").expect("write");
        let collection = Collection::load(dir.path().to_path_buf()).expect("load");
        assert!(collection.entries().is_empty());
        assert!(fs::read_dir(dir.path())
            .expect("read dir")
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().contains("corrupt-")));
    }

    #[test]
    fn stable_ids_are_path_dependent() {
        assert_eq!(stable_id("game-a"), stable_id("game-a"));
        assert_ne!(stable_id("game-a"), stable_id("game-b"));
        assert_eq!(entry("/games/a.cue").id, entry("/games/a.cue").id);
        let missing = Path::new("/games/not-created-yet.cue");
        let id = entry(missing.to_str().unwrap()).id;
        assert_eq!(id, GameEntry::new(missing).id);
    }

    #[test]
    fn save_load_and_record_played() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut collection = Collection::load(dir.path().to_path_buf()).expect("load");
        let path = dir.path().join("Game (USA).cue");
        fs::write(&path, b"game").expect("write game");
        assert!(collection.add_game(&path).expect("add"));
        assert!(!collection.add_game(&path).expect("duplicate"));
        assert!(collection.record_played(&path).expect("record"));
        assert_eq!(collection.entries()[0].play_count, 1);
        assert!(collection.entries()[0].last_played.is_some());

        let loaded = Collection::load(dir.path().to_path_buf()).expect("reload");
        assert_eq!(loaded.entries().len(), 1);
        assert_eq!(loaded.entries()[0].play_count, 1);
    }

    #[test]
    fn migrates_recent_games_without_duplicates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("Game.cue");
        fs::write(&path, b"game").expect("write game");
        let config = Config {
            last_game: path.to_string_lossy().into_owned(),
            recent_games: vec![path.to_string_lossy().into_owned()],
            ..Config::default()
        };
        let mut collection = Collection::load(dir.path().join("collection")).expect("load");
        assert!(collection.migrate_from_config(&config).expect("migrate"));
        assert!(!collection
            .migrate_from_config(&config)
            .expect("migrate again"));
        assert_eq!(collection.entries().len(), 1);

        let reloaded = Collection::load(dir.path().join("collection")).expect("reload");
        let later_selection = Config {
            last_game: dir
                .path()
                .join("Never booted.cue")
                .to_string_lossy()
                .into_owned(),
            ..Config::default()
        };
        let mut reloaded = reloaded;
        assert!(!reloaded
            .migrate_from_config(&later_selection)
            .expect("selection must not migrate after the first run"));
        assert_eq!(reloaded.entries().len(), 1);
    }

    #[test]
    fn migration_caps_recent_history_at_ten() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config {
            recent_games: (0..12)
                .map(|index| format!("/games/Game {index}.cue"))
                .collect(),
            ..Config::default()
        };
        let mut collection = Collection::load(dir.path().join("collection")).expect("load");
        collection.migrate_from_config(&config).expect("migrate");
        assert_eq!(collection.entries().len(), 10);
    }

    #[test]
    fn discovers_matching_screenshots() {
        let dir = tempfile::tempdir().expect("tempdir");
        let shots = dir.path().join("screenshots");
        fs::create_dir_all(&shots).expect("create shots");
        fs::write(shots.join("Game (USA)-20260101000000.jpg"), b"shot").expect("shot");
        fs::write(shots.join("Other-20260101000000.jpg"), b"shot").expect("other");
        fs::write(shots.join("Game (USA) Extra-20260101000000.jpg"), b"shot")
            .expect("prefix collision");
        let mut collection = Collection::load(dir.path().join("collection")).expect("load");
        collection
            .add_game(Path::new("/games/Game (USA).cue"))
            .expect("add");
        assert!(collection.discover_screenshots(&shots).expect("discover"));
        assert_eq!(collection.entries()[0].screenshots.len(), 1);
        assert!(!collection
            .discover_screenshots(&shots)
            .expect("discover again"));
    }

    #[test]
    fn screenshot_matching_preserves_dots_and_accepts_edited_titles() {
        assert_eq!(screenshot_prefix("Game-1-20260101000000"), Some("Game-1"));
        assert_eq!(
            screenshot_prefix("Game.v1-20260101000000-2"),
            Some("Game.v1")
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let shots = dir.path().join("screenshots");
        fs::create_dir_all(&shots).expect("create shots");
        fs::write(shots.join("Game.v1-20260101000000.jpg"), b"shot").expect("dotted shot");
        fs::write(shots.join("Edited Title-20260101000000.jpg"), b"shot").expect("title shot");
        let mut collection = Collection::load(dir.path().join("collection")).expect("load");
        collection
            .add_game(Path::new("/games/Game.v1.cue"))
            .expect("add");
        let entry = &mut collection.entries[0];
        entry.title = "Edited Title".into();
        collection.save().expect("save");
        assert!(collection.discover_screenshots(&shots).expect("discover"));
        assert_eq!(collection.entries()[0].screenshots.len(), 2);
    }

    #[test]
    fn attaches_new_screenshots_to_the_played_game() {
        let dir = tempfile::tempdir().expect("tempdir");
        let game = dir.path().join("Game.v1.cue");
        fs::write(&game, b"game").expect("write game");
        let shot = dir.path().join("Game.v1-20260101000000.jpg");
        fs::write(&shot, b"shot").expect("write shot");
        let mut collection = Collection::load(dir.path().join("collection")).expect("load");
        collection.record_played(&game).expect("record");
        assert!(collection.attach_screenshot(&game, &shot).expect("attach"));
        assert!(!collection
            .attach_screenshot(&game, &shot)
            .expect("duplicate"));
        let loaded = Collection::load(dir.path().join("collection")).expect("reload");
        assert_eq!(loaded.entries()[0].screenshots, vec![shot]);
    }

    #[test]
    fn discovers_all_matching_screenshots_without_an_arbitrary_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let shots = dir.path().join("screenshots");
        fs::create_dir_all(&shots).expect("create shots");
        for index in 0..10 {
            fs::write(
                shots.join(format!("Game-2026010100000{index}.jpg")),
                b"shot",
            )
            .expect("shot");
        }
        let mut collection = Collection::load(dir.path().join("collection")).expect("load");
        collection
            .add_game(Path::new("/games/Game.cue"))
            .expect("add");
        assert!(collection.discover_screenshots(&shots).expect("discover"));
        assert_eq!(collection.entries()[0].screenshots.len(), 10);
    }

    #[test]
    fn rejects_invalid_images() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bad = dir.path().join("not-image.png");
        fs::write(&bad, b"not an image").expect("write");
        assert!(load_image(&bad).is_err());
    }

    #[test]
    fn accepts_jpeg_png_and_webp_images() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = image::RgbaImage::from_pixel(12, 8, image::Rgba([10, 20, 30, 255]));
        for (extension, format) in [
            ("jpg", image::ImageFormat::Jpeg),
            ("png", image::ImageFormat::Png),
            ("webp", image::ImageFormat::WebP),
        ] {
            let path = dir.path().join(format!("source.{extension}"));
            image::DynamicImage::ImageRgba8(source.clone())
                .save_with_format(&path, format)
                .expect("save test image");
            let decoded = load_image(&path).expect("decode test image");
            assert_eq!((decoded.width(), decoded.height()), (12, 8));
        }
    }

    #[test]
    fn missing_screenshots_do_not_produce_thumbnail_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let collection = Collection::load(dir.path().to_path_buf()).expect("load");
        let entry = GameEntry::new(Path::new("/games/Game.cue"));
        assert!(collection
            .screenshot_thumbnail(&entry, &dir.path().join("missing.jpg"))
            .is_none());
    }

    #[test]
    fn rating_assets_are_valid_badges() {
        for rating in Rating::ALL {
            let image = image::load_from_memory(rating.image_bytes()).expect("rating image");
            assert_eq!(image.width(), 406);
            assert_eq!(image.height(), 570);
            assert_eq!(image.width() * 285, image.height() * 203);
            let rgba = image.to_rgba8();
            assert!(rgba.pixels().any(|pixel| pixel[3] == 0));
            assert!(rgba.pixels().any(|pixel| {
                pixel[0] == 255 && pixel[1] == 255 && pixel[2] == 255 && pixel[3] == 255
            }));
            assert!(rgba.pixels().any(|pixel| {
                pixel[0] == 0 && pixel[1] == 0 && pixel[2] == 0 && pixel[3] == 255
            }));
            let mut min_x = rgba.width();
            let mut min_y = rgba.height();
            let mut max_x = 0;
            let mut max_y = 0;
            for (x, y, pixel) in rgba.enumerate_pixels() {
                if pixel[3] > 0 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
            assert!(min_x >= 12, "{} left margin", rating.short_label());
            assert!(min_y >= 12, "{} top margin", rating.short_label());
            assert!(
                rgba.width() - 1 - max_x >= 12,
                "{} right margin",
                rating.short_label()
            );
            assert!(
                rgba.height() - 1 - max_y >= 12,
                "{} bottom margin",
                rating.short_label()
            );
        }
    }

    #[test]
    fn worker_decodes_images_off_the_collection_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.png");
        image::RgbaImage::from_pixel(32, 24, image::Rgba([20, 40, 60, 255]))
            .save(&source)
            .expect("save source");
        let worker = CollectionWorker::spawn(dir.path().join("collection"));
        assert!(worker
            .register_texture("test-texture".into(), source, [16, 16])
            .is_some());
        let event = worker
            .events
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker event");
        let CollectionResult::Texture { key, result, .. } = event else {
            panic!("expected texture event");
        };
        assert_eq!(key, "test-texture");
        assert_eq!(result.expect("decoded texture").dimensions(), (16, 12));
    }

    #[test]
    fn cancelled_texture_requests_are_skipped_by_the_worker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.png");
        image::RgbaImage::from_pixel(32, 24, image::Rgba([20, 40, 60, 255]))
            .save(&source)
            .expect("save source");
        let worker = CollectionWorker::spawn(dir.path().join("collection"));
        assert!(worker
            .register_texture("cancelled".into(), source.clone(), [16, 16])
            .is_some());
        worker.cancel_texture("cancelled");
        assert!(matches!(
            worker
                .events
                .recv_timeout(std::time::Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(worker
            .register_texture("cancelled".into(), source, [16, 16])
            .is_some());
        assert!(matches!(
            worker.events.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(CollectionResult::Texture { key, .. }) if key == "cancelled"
        ));
    }

    #[test]
    fn worker_writes_imported_assets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.png");
        image::RgbaImage::from_pixel(32, 24, image::Rgba([20, 40, 60, 255]))
            .save(&source)
            .expect("save source");
        let root = dir.path().join("collection");
        let worker = CollectionWorker::spawn(root.clone());
        assert!(worker.send(CollectionJob::Import {
            id: "0123456789abcdef".into(),
            kind: CollectionImportKind::BoxArt,
            source,
            generation: 0,
        }));
        let event = worker
            .events
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker event");
        let CollectionResult::Import { result, .. } = event else {
            panic!("expected import event");
        };
        let path = result.expect("imported box art");
        assert!(path.exists());
        assert!(root.join("thumbnails/0123456789abcdef-boxart.jpg").exists());
    }

    #[test]
    fn imports_art_and_screenshots_with_thumbnails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.png");
        image::RgbaImage::from_pixel(32, 24, image::Rgba([20, 40, 60, 255]))
            .save(&source)
            .expect("save source");
        let mut collection = Collection::load(dir.path().join("collection")).expect("load");
        let root = dir.path().join("collection");
        let game = dir.path().join("Game.cue");
        fs::write(&game, b"game").expect("write game");
        collection.add_game(&game).expect("add");
        let id = collection.entries()[0].id.clone();
        let art = write_box_art(&root, &id, &source).expect("art");
        assert!(art.exists());
        collection.set_box_art(&id, art.clone()).expect("set art");
        assert!(collection.entries()[0].box_art.is_some());
        assert_eq!(
            collection.artwork_for(&collection.entries()[0]),
            Some(art.clone())
        );
        let shot = write_screenshot(&root, &id, &source).expect("shot");
        assert!(shot.exists());
        assert!(collection
            .add_screenshot(&id, shot.clone())
            .expect("add shot"));
        assert_eq!(collection.entries()[0].screenshots.len(), 1);
        let thumbnail = collection
            .screenshot_thumbnail(&collection.entries()[0], &shot)
            .expect("thumbnail");
        assert!(thumbnail.exists());
        assert_ne!(thumbnail, shot);
        assert!(collection
            .thumbnail_for(collection.entries().iter().next().unwrap())
            .is_some());
        let mut without_art = collection.entries()[0].clone();
        without_art.box_art = None;
        assert!(collection.box_art_for(&without_art).is_none());
        assert!(collection.artwork_for(&without_art).is_some());

        let copied_art = write_box_art(&root, &id, &shot).expect("screenshot as art");
        assert!(copied_art.ends_with("boxart.png"));
        assert_ne!(copied_art, shot);
    }
}
