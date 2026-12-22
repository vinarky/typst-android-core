use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use chrono::{Datelike, Local};
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime, Duration};
use typst::syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};

use crate::packages;

/// Cached font set shared across compilations so cold font loading happens only once.
pub struct FontStore {
    pub book: LazyHash<FontBook>,
    pub fonts: Vec<Font>,
}

impl FontStore {
    pub fn load(extra_font_dirs: &[PathBuf]) -> Self {
        let mut fonts = Vec::new();
        for data in typst_assets::fonts() {
            let bytes = Bytes::new(data);
            for font in Font::iter(bytes) {
                fonts.push(font);
            }
        }
        // Load Android system fonts when accessible
        let sys_fonts = Path::new("/system/fonts");
        if sys_fonts.exists() {
            load_fonts_from_dir(sys_fonts, &mut fonts);
        }
        for dir in extra_font_dirs {
            if dir != sys_fonts {
                load_fonts_from_dir(dir, &mut fonts);
            }
        }
        let book = LazyHash::new(FontBook::from_fonts(&fonts));
        Self { book, fonts }
    }
}

fn load_fonts_from_dir(dir: &Path, out: &mut Vec<Font>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            load_fonts_from_dir(&path, out);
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
        if let Ok(raw) = fs::read(&path) {
            let bytes = Bytes::new(raw);
            for font in Font::iter(bytes) {
                out.push(font);
            }
        }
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
