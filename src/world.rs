use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{Datelike, Local};
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime, Duration};
use typst::syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};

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
        for dir in extra_font_dirs {
            load_fonts_from_dir(dir, &mut fonts);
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

/// Per-compilation Typst `World` backed by a local project directory on Android.
pub struct AndroidWorld<'a> {
    root: PathBuf,
    main_id: FileId,
    library: LazyHash<Library>,
    font_store: &'a FontStore,
    sources: Mutex<HashMap<FileId, Source>>,
    files: Mutex<HashMap<FileId, Bytes>>,
    today: Datetime,
}

impl<'a> AndroidWorld<'a> {
    pub fn new(root: PathBuf, main_rel: &str, font_store: &'a FontStore) -> Self {
        let vpath = VirtualPath::new(main_rel).unwrap_or_else(|_| VirtualPath::new("main.typ").unwrap());
        let main_id = FileId::new(RootedPath::new(VirtualRoot::Project, vpath));
        let now = Local::now();
        let today = Datetime::from_ymd(now.year(), now.month() as u8, now.day() as u8)
            .unwrap_or_else(|| Datetime::from_ymd(2026, 1, 1).unwrap());
        Self {
            root,
            main_id,
            library: LazyHash::new(Library::default()),
            font_store,
            sources: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            today,
        }
    }

    fn resolve_path(&self, id: FileId) -> FileResult<PathBuf> {
        if matches!(id.root(), VirtualRoot::Package(_)) {
            return Err(FileError::Other(Some(
                "Package resolution (@preview/*) will be added in v0.2.0".into(),
            )));
        }
        id.vpath()
            .realize(&self.root)
            .ok_or_else(|| FileError::AccessDenied)
    }
}

impl World for AndroidWorld<'_> {
    fn library(&self) -> &LazyHash<Library> {
        &self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.font_store.book
    }

    fn main(&self) -> FileId {
        self.main_id
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if let Some(cached) = self.sources.lock().ok().and_then(|m| m.get(&id).cloned()) {
            return Ok(cached);
        }
        let path = self.resolve_path(id)?;
        let text = fs::read_to_string(&path).map_err(|e| FileError::from_io(e, &path))?;
        let source = Source::new(id, text);
        if let Ok(mut map) = self.sources.lock() {
            map.insert(id, source.clone());
        }
        Ok(source)
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        if let Some(cached) = self.files.lock().ok().and_then(|m| m.get(&id).cloned()) {
            return Ok(cached);
        }
        let path = self.resolve_path(id)?;
        let raw = fs::read(&path).map_err(|e| FileError::from_io(e, &path))?;
        let bytes = Bytes::new(raw);
        if let Ok(mut map) = self.files.lock() {
            map.insert(id, bytes.clone());
        }
        Ok(bytes)
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.font_store.fonts.get(index).cloned()
    }

    fn today(&self, _offset: Option<Duration>) -> Option<Datetime> {
        Some(self.today)
    }
}
