use std::collections::HashMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use chrono::{Datelike, Local};
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime, Duration};
use typst::syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, World};

use crate::packages;

/// Cached font set shared across compilations so cold font loading happens only once.
pub struct FontStore {
    pub book: LazyHash<FontBook>,
    pub fonts: Vec<Font>,
    pub sources: Vec<FontSource>,
    pub paths: Vec<Option<PathBuf>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FontSource {
    Project,
    Global,
    System,
    Builtin,
}

impl FontSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Global => "global",
            Self::System => "system",
            Self::Builtin => "builtin",
        }
    }
}

impl FontStore {
    pub fn load(extra_font_dirs: &[PathBuf]) -> Self {
        let mut fonts = Vec::new();
        let mut sources = Vec::new();
        let mut paths = Vec::new();
        for dir in extra_font_dirs {
            if dir != Path::new("/system/fonts") {
                let before = fonts.len();
                load_fonts_from_dir(dir, &mut fonts, &mut paths);
                sources.extend(std::iter::repeat_n(
                    FontSource::Global,
                    fonts.len() - before,
                ));
            }
        }

        // Load Android system fonts when accessible
        let sys_fonts = Path::new("/system/fonts");
        if sys_fonts.exists() {
            let before = fonts.len();
            load_fonts_from_dir(sys_fonts, &mut fonts, &mut paths);
            sources.extend(std::iter::repeat_n(
                FontSource::System,
                fonts.len() - before,
            ));
        }

        for data in typst_assets::fonts() {
            let bytes = Bytes::new(data);
            for font in Font::iter(bytes) {
                fonts.push(font);
                sources.push(FontSource::Builtin);
                paths.push(None);
            }
        }
        Self::from_fonts(fonts, sources, paths)
    }

    pub fn with_project_fonts(global: &Self, project_dir: &Path) -> Self {
        let mut fonts = Vec::new();
        let mut paths = Vec::new();
        load_fonts_from_dir(project_dir, &mut fonts, &mut paths);
        let mut sources = vec![FontSource::Project; fonts.len()];
        fonts.extend(global.fonts.iter().cloned());
        sources.extend(global.sources.iter().copied());
        paths.extend(global.paths.iter().cloned());
        Self::from_fonts(fonts, sources, paths)
    }

    pub fn project_signature(project_dir: &Path) -> u64 {
        let mut paths = Vec::new();
        collect_font_paths(project_dir, &mut paths);
        paths.sort();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for path in paths {
            path.hash(&mut hasher);
            if let Ok(metadata) = fs::metadata(&path) {
                metadata.len().hash(&mut hasher);
                metadata.modified().ok().hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    fn from_fonts(fonts: Vec<Font>, sources: Vec<FontSource>, paths: Vec<Option<PathBuf>>) -> Self {
        let book = LazyHash::new(FontBook::from_fonts(&fonts));
        Self {
            book,
            fonts,
            sources,
            paths,
        }
    }
}

fn collect_font_paths(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            collect_font_paths(&path, out);
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if !matches!(ext.as_str(), "ttf" | "otf" | "ttc" | "otc") {
            continue;
        }
        out.push(path);
    }
}

fn load_fonts_from_dir(dir: &Path, out: &mut Vec<Font>, paths: &mut Vec<Option<PathBuf>>) {
    let mut font_paths = Vec::new();
    collect_font_paths(dir, &mut font_paths);
    for path in font_paths {
        if let Ok(raw) = fs::read(&path) {
            let bytes = Bytes::new(raw);
            for font in Font::iter(bytes) {
                out.push(font);
                paths.push(Some(path.clone()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_font_overrides_same_global_font_family() {
        let Some(data) = typst_assets::fonts().next() else {
            panic!("Typst assets should contain a font");
        };
        let project_dir =
            std::env::temp_dir().join(format!("typst-project-font-test-{}", std::process::id()));
        fs::create_dir_all(&project_dir).unwrap();
        let font_path = project_dir.join("font.ttf");
        fs::write(&font_path, data).unwrap();

        let global = FontStore::load(&[]);
        let project = FontStore::with_project_fonts(&global, &project_dir);
        let (project_font, project_path) = project
            .fonts
            .iter()
            .zip(project.paths.iter())
            .find(|(_, path)| path.as_ref() == Some(&font_path))
            .expect("project font should load");
        let info = project_font.info();
        let selected = project
            .book
            .select(&info.family.to_lowercase(), info.variant)
            .expect("project font family should be selectable");

        assert_eq!(project.sources[selected], FontSource::Project);
        assert_eq!(project_path.as_ref(), Some(&font_path));
        fs::remove_dir_all(project_dir).unwrap();
    }
}

struct CachedSource {
    mtime: Option<SystemTime>,
    len: u64,
    source: Source,
}

struct CachedBytes {
    mtime: Option<SystemTime>,
    len: u64,
    bytes: Bytes,
}

/// Persistent in-memory file & live-editor-buffer cache shared across compilations.
/// Using `Source::replace` keeps Typst's internal AST & comemo memoization hot!
#[derive(Default)]
pub struct FileCache {
    sources: Mutex<HashMap<PathBuf, CachedSource>>,
    files: Mutex<HashMap<PathBuf, CachedBytes>>,
    live_overlays: Mutex<HashMap<PathBuf, Source>>,
}

impl FileCache {
    pub fn clear(&self) {
        if let Ok(mut m) = self.sources.lock() {
            m.clear();
        }
        if let Ok(mut m) = self.files.lock() {
            m.clear();
        }
        if let Ok(mut m) = self.live_overlays.lock() {
            m.clear();
        }
    }

    pub fn update_live_overlay(&self, abs_path: PathBuf, id: FileId, text: &str) {
        if let Ok(mut map) = self.live_overlays.lock() {
            if let Some(existing) = map.get_mut(&abs_path) {
                if existing.id() == id {
                    existing.replace(text);
                    return;
                }
            }
            map.insert(abs_path, Source::new(id, text.to_owned()));
        }
    }

    pub fn edit_live_overlay(
        &self,
        abs_path: &Path,
        id: FileId,
        start_byte: usize,
        end_byte: usize,
        replacement: &str,
    ) -> bool {
        if let Ok(mut map) = self.live_overlays.lock() {
            if let Some(existing) = map.get_mut(abs_path) {
                if existing.id() == id {
                    let len = existing.text().len();
                    let s = start_byte.min(len);
                    let e = end_byte.max(s).min(len);
                    if existing.text().is_char_boundary(s) && existing.text().is_char_boundary(e) {
                        existing.edit(s..e, replacement);
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn clear_live_overlay(&self, abs_path: &Path) {
        if let Ok(mut map) = self.live_overlays.lock() {
            map.remove(abs_path);
        }
    }

    pub fn load_source(&self, id: FileId, path: &Path) -> FileResult<Source> {
        if let Ok(overlays) = self.live_overlays.lock() {
            if let Some(src) = overlays.get(path) {
                if src.id() == id {
                    return Ok(src.clone());
                }
            }
        }

        let meta = fs::metadata(path).map_err(|e| FileError::from_io(e, path))?;
        let mtime = meta.modified().ok();
        let len = meta.len();

        if let Ok(map) = self.sources.lock() {
            if let Some(entry) = map.get(path) {
                if entry.mtime == mtime && entry.len == len && entry.source.id() == id {
                    return Ok(entry.source.clone());
                }
            }
        }

        let text = fs::read_to_string(path).map_err(|e| FileError::from_io(e, path))?;
        let source = Source::new(id, text);
        if let Ok(mut map) = self.sources.lock() {
            map.insert(
                path.to_path_buf(),
                CachedSource {
                    mtime,
                    len,
                    source: source.clone(),
                },
            );
        }
        Ok(source)
    }

    pub fn load_bytes(&self, path: &Path) -> FileResult<Bytes> {
        let meta = fs::metadata(path).map_err(|e| FileError::from_io(e, path))?;
        let mtime = meta.modified().ok();
        let len = meta.len();

        if let Ok(map) = self.files.lock() {
            if let Some(entry) = map.get(path) {
                if entry.mtime == mtime && entry.len == len {
                    return Ok(entry.bytes.clone());
                }
            }
        }

        let raw = fs::read(path).map_err(|e| FileError::from_io(e, path))?;
        let bytes = Bytes::new(raw);
        if let Ok(mut map) = self.files.lock() {
            map.insert(
                path.to_path_buf(),
                CachedBytes {
                    mtime,
                    len,
                    bytes: bytes.clone(),
                },
            );
        }
        Ok(bytes)
    }
}

/// Per-compilation Typst `World` backed by shared `Library`, `FontStore`, `FileCache`,
/// and `@preview/*` package cache.
pub struct AndroidWorld<'a> {
    pub root: PathBuf,
    cache_dir: PathBuf,
    offline_only: bool,
    main_id: FileId,
    library: &'a LazyHash<Library>,
    font_store: &'a FontStore,
    file_cache: &'a FileCache,
    today: Datetime,
}

impl<'a> AndroidWorld<'a> {
    pub fn new(
        root: PathBuf,
        main_rel: &str,
        cache_dir: PathBuf,
        offline_only: bool,
        library: &'a LazyHash<Library>,
        font_store: &'a FontStore,
        file_cache: &'a FileCache,
    ) -> Self {
        let vpath =
            VirtualPath::new(main_rel).unwrap_or_else(|_| VirtualPath::new("main.typ").unwrap());
        let main_id = FileId::new(RootedPath::new(VirtualRoot::Project, vpath));
        let now = Local::now();
        let today = Datetime::from_ymd(now.year(), now.month() as u8, now.day() as u8)
            .unwrap_or_else(|| Datetime::from_ymd(2026, 1, 1).unwrap());
        Self {
            root,
            cache_dir,
            offline_only,
            main_id,
            library,
            font_store,
            file_cache,
            today,
        }
    }

    fn resolve_path(&self, id: FileId) -> FileResult<PathBuf> {
        let base_root = match id.root() {
            VirtualRoot::Project => self.root.clone(),
            VirtualRoot::Package(spec) => {
                packages::resolve_package(&self.cache_dir, spec, self.offline_only)?
            }
        };
        id.vpath()
            .realize(&base_root)
            .map_err(|_| FileError::AccessDenied)
    }
}

impl World for AndroidWorld<'_> {
    fn library(&self) -> &LazyHash<Library> {
        self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.font_store.book
    }

    fn main(&self) -> FileId {
        self.main_id
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        let path = self.resolve_path(id)?;
        self.file_cache.load_source(id, &path)
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        let path = self.resolve_path(id)?;
        self.file_cache.load_bytes(&path)
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.font_store.fonts.get(index).cloned()
    }

    fn today(&self, _offset: Option<Duration>) -> Option<Datetime> {
        Some(self.today)
    }
}

impl typst_ide::IdeWorld for AndroidWorld<'_> {
    fn upcast(&self) -> &dyn World {
        self
    }
}
