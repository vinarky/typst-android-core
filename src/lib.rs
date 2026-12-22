mod packages;
mod world;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use jni::objects::{JByteBuffer, JClass, JString};
use jni::sys::{jboolean, jdouble, jfloat, jint, jlong, jstring};
use jni::JNIEnv;
use serde::Serialize;
use typst::diag::SourceDiagnostic;
use typst::introspection::PagedPosition;
use typst::layout::{Abs, Point};
use typst::syntax::{FileId, RootedPath, VirtualPath, VirtualRoot};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World, WorldExt};
use typst_ide::Jump;
use typst_layout::PagedDocument;

use crate::world::{AndroidWorld, FileCache, FontStore};

static LIBRARY: OnceLock<LazyHash<Library>> = OnceLock::new();
static FONT_STORE: OnceLock<RwLock<FontStore>> = OnceLock::new();
static PROJECT_FONT_STORE: OnceLock<Mutex<Option<(PathBuf, u64, Arc<FontStore>)>>> =
    OnceLock::new();
static FILE_CACHE: OnceLock<FileCache> = OnceLock::new();
static CACHE_DIR: OnceLock<RwLock<PathBuf>> = OnceLock::new();
static LAST_COMPILED: OnceLock<Mutex<Option<LastCompiled>>> = OnceLock::new();

struct LastCompiled {
    project_dir: PathBuf,
    main_file: String,
    cache_dir: PathBuf,
    document: PagedDocument,
}

#[derive(Serialize)]
struct DiagnosticJson {
    file: Option<String>,
    line: Option<usize>,
    column: Option<usize>,
    message: String,
    hints: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompileResultJson {
    ok: bool,
    pdf_path: Option<String>,
    page_count: usize,
    duration_ms: u64,
    errors: Vec<DiagnosticJson>,
    warnings: Vec<DiagnosticJson>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LiveCompileResultJson {
    ok: bool,
    page_count: usize,
    duration_ms: u64,
    page_sizes: Vec<[f64; 2]>, // [widthPt, heightPt] per page
    page_hashes: Vec<String>,  // 128-bit frame hash per page for exact dirty-page diffing
    errors: Vec<DiagnosticJson>,
    warnings: Vec<DiagnosticJson>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JumpToSourceJson {
    ok: bool,
    file: Option<String>,
    line: Option<usize>,
    column: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JumpToPdfJson {
    ok: bool,
    page: Option<usize>, // 0-indexed page number matching PDFium / live renderer
    x_pt: Option<f64>,
    y_pt: Option<f64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FontFaceJson {
    family: String,
    style: String,
    weight: u16,
    source: String,
    path: Option<String>,
}

fn shared_library() -> &'static LazyHash<Library> {
    LIBRARY.get_or_init(|| LazyHash::new(Library::default()))
}

fn font_store() -> &'static RwLock<FontStore> {
    FONT_STORE.get_or_init(|| RwLock::new(FontStore::load(&[])))
}

fn project_font_store_cache() -> &'static Mutex<Option<(PathBuf, u64, Arc<FontStore>)>> {
    PROJECT_FONT_STORE.get_or_init(|| Mutex::new(None))
}

fn project_font_store(global: &FontStore, project_dir: &Path) -> Arc<FontStore> {
    let signature = FontStore::project_signature(project_dir);
    let mut cached = project_font_store_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_path, cached_signature, store)) = cached.as_ref() {
        if cached_path == project_dir && *cached_signature == signature {
            return Arc::clone(store);
        }
    }

    let store = Arc::new(FontStore::with_project_fonts(global, project_dir));
    *cached = Some((project_dir.to_path_buf(), signature, Arc::clone(&store)));
    store
}

fn clear_project_font_stores() {
    let mut cached = project_font_store_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *cached = None;
}

fn file_cache() -> &'static FileCache {
    FILE_CACHE.get_or_init(FileCache::default)
}

fn cache_dir_lock() -> &'static RwLock<PathBuf> {
    CACHE_DIR.get_or_init(|| RwLock::new(PathBuf::from("/tmp/typst-cache")))
}

fn last_compiled() -> &'static Mutex<Option<LastCompiled>> {
    LAST_COMPILED.get_or_init(|| Mutex::new(None))
}

fn format_diagnostic(world: &AndroidWorld<'_>, diag: &SourceDiagnostic) -> DiagnosticJson {
    let span = diag.span;
    let (file, line, column) = if let Some(id) = span.id() {
        let path_str = id.vpath().get_with_slash().to_string();
        let (ln, col) = world
            .range(span)
            .zip(world.source(id).ok())
            .map(|(range, src)| {
                let line_idx = src.lines().byte_to_line(range.start);
                let col_idx = src.lines().byte_to_column(range.start);
                (line_idx.map(|l| l + 1), col_idx.map(|c| c + 1))
            })
            .unwrap_or((None, None));
        (Some(path_str), ln, col)
    } else {
        (None, None, None)
    };

    DiagnosticJson {
        file,
        line,
        column,
        message: diag.message.to_string(),
        hints: diag.hints.iter().map(|h| h.v.to_string()).collect(),
    }
}

fn make_jstring(env: &mut JNIEnv, value: &str) -> jstring {
    env.new_string(value)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn get_string(env: &mut JNIEnv, s: &JString) -> Result<String, String> {
    env.get_string(s)
        .map(|j| j.into())
        .map_err(|e| format!("Invalid Java string: {e}"))
}

#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeVersion(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    make_jstring(&mut env, "0.15.1")
}

#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeInit(
    mut env: JNIEnv,
    _class: JClass,
    cache_dir: JString,
    fonts_dir: JString,
) -> jstring {
    let cache_str = get_string(&mut env, &cache_dir).unwrap_or_default();
    if !cache_str.is_empty() {
        let p = PathBuf::from(&cache_str);
        let _ = fs::create_dir_all(&p);
        if let Ok(mut guard) = cache_dir_lock().write() {
            *guard = p;
        }
    }

    let fonts_str = get_string(&mut env, &fonts_dir).unwrap_or_default();
    let mut dirs = Vec::new();
    if !fonts_str.is_empty() {
        dirs.push(PathBuf::from(fonts_str));
    }

    let _ = shared_library();
    let count = if FONT_STORE.get().is_none() {
        let loaded = FontStore::load(&dirs);
        let n = loaded.fonts.len();
        let _ = FONT_STORE.set(RwLock::new(loaded));
        n
    } else {
        font_store().read().map(|s| s.fonts.len()).unwrap_or(0)
    };

    let msg = format!("{{\"ok\":true,\"fonts\":{count}}}");
    make_jstring(&mut env, &msg)
}

#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeReloadFonts(
    mut env: JNIEnv,
    _class: JClass,
    fonts_dir: JString,
) -> jstring {
    let fonts_str = get_string(&mut env, &fonts_dir).unwrap_or_default();
    let mut dirs = Vec::new();
    if !fonts_str.is_empty() {
        dirs.push(PathBuf::from(fonts_str));
    }
    let loaded = FontStore::load(&dirs);
    let count = loaded.fonts.len();
    if let Ok(mut guard) = font_store().write() {
        *guard = loaded;
    }
    clear_project_font_stores();
    let msg = format!("{{\"ok\":true,\"fonts\":{count}}}");
    make_jstring(&mut env, &msg)
}

#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeListFonts(
    mut env: JNIEnv,
    _class: JClass,
    project_dir: JString,
) -> jstring {
    let project_dir = match get_string(&mut env, &project_dir) {
        Ok(path) => PathBuf::from(path),
        Err(error) => {
            let msg = format!(
                "{{\"ok\":false,\"error\":{}}}",
                serde_json::to_string(&error).unwrap_or_default()
            );
            return make_jstring(&mut env, &msg);
        }
    };
    let global_store = match font_store().read() {
        Ok(store) => store,
        Err(_) => {
            return make_jstring(
                &mut env,
                "{\"ok\":false,\"error\":\"Font store lock poisoned\"}",
            )
        }
    };
    let project_store = if project_dir.as_os_str().is_empty() {
        None
    } else {
        Some(project_font_store(&global_store, &project_dir))
    };
    let store = project_store.as_deref().unwrap_or(&global_store);
    let fonts: Vec<FontFaceJson> = store
        .fonts
        .iter()
        .zip(store.sources.iter())
        .zip(store.paths.iter())
        .map(|((font, source), path)| FontFaceJson {
            family: font.info().family.clone(),
            style: format!("{:?}", font.info().variant.style).to_lowercase(),
            weight: font.info().variant.weight.to_number(),
            source: source.as_str().to_string(),
            path: path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
        })
        .collect();
    let result = serde_json::json!({ "ok": true, "fonts": fonts });
    make_jstring(&mut env, &result.to_string())
}

#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeValidateFont(
    mut env: JNIEnv,
    _class: JClass,
    font_path: JString,
) -> jstring {
    let path = match get_string(&mut env, &font_path) {
        Ok(path) => PathBuf::from(path),
        Err(error) => {
            let msg = format!(
                "{{\"ok\":false,\"error\":{}}}",
                serde_json::to_string(&error).unwrap_or_default()
            );
            return make_jstring(&mut env, &msg);
        }
    };
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        Err(error) => {
            let msg = format!(
                "{{\"ok\":false,\"error\":{}}}",
                serde_json::to_string(&error.to_string()).unwrap_or_default()
            );
            return make_jstring(&mut env, &msg);
        }
    };
    let faces = typst::text::Font::iter(typst::foundations::Bytes::new(raw)).count();
    if faces == 0 {
        return make_jstring(
            &mut env,
            "{\"ok\":false,\"error\":\"No readable font faces found\"}",
        );
    }
    let result = serde_json::json!({ "ok": true, "faces": faces });
    make_jstring(&mut env, &result.to_string())
}

#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeClearCache(
    mut env: JNIEnv,
    _class: JClass,
    clear_packages: jboolean,
) -> jstring {
    file_cache().clear();
    if let Ok(mut guard) = last_compiled().lock() {
        *guard = None;
    }
    if clear_packages != 0 {
        let dir = cache_dir_lock().read().map(|p| p.clone()).unwrap_or_default();
        if let Err(e) = packages::clear_package_cache(&dir) {
            let msg = format!(
                "{{\"ok\":false,\"error\":{}}}",
                serde_json::to_string(&e).unwrap_or_default()
            );
            return make_jstring(&mut env, &msg);
        }
    }
    make_jstring(&mut env, "{\"ok\":true}")
}

#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeClearLiveBuffer(
    mut env: JNIEnv,
    _class: JClass,
    abs_path: JString,
) {
    if let Ok(p) = get_string(&mut env, &abs_path) {
        file_cache().clear_live_overlay(&PathBuf::from(p));
    }
}

/// Applies an incremental UTF-8 byte range edit directly to the in-RAM `Source` overlay.
/// Returns `true` if the overlay existed and was edited incrementally, `false` if caller should seed full text.
#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeEditLiveBuffer(
    mut env: JNIEnv,
    _class: JClass,
    project_dir: JString,
    active_file_rel: JString,
    start_byte: jint,
    end_byte: jint,
    replacement: JString,
) -> jboolean {
    let (Ok(root_str), Ok(active_rel), Ok(rep_str)) = (
        get_string(&mut env, &project_dir),
        get_string(&mut env, &active_file_rel),
        get_string(&mut env, &replacement),
    ) else {
        return 0;
    };
    let root_path = PathBuf::from(&root_str);
    let Ok(vpath) = VirtualPath::new(&active_rel) else {
        return 0;
    };
    let active_id = FileId::new(RootedPath::new(VirtualRoot::Project, vpath));
    let Ok(abs_active) = active_id.vpath().realize(&root_path) else {
        return 0;
    };
    let ok = file_cache().edit_live_overlay(
        &abs_active,
        active_id,
        start_byte.max(0) as usize,
        end_byte.max(0) as usize,
        &rep_str,
    );
    if ok { 1 } else { 0 }
}

/// Returns `[width, height]` in pixels for a page at the given `pixel_per_pt` so Kotlin can
/// allocate/reuse an exact-sized direct ByteBuffer + Bitmap before rendering zero-copy.
#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeMeasureLivePage(
    mut env: JNIEnv,
    _class: JClass,
    page_index: jint,
    pixel_per_pt: jfloat,
) -> jstring {
    let guard = match last_compiled().lock() {
        Ok(g) => g,
        Err(_) => return make_jstring(&mut env, "{\"ok\":false}"),
    };
    let Some(last) = guard.as_ref() else {
        return make_jstring(&mut env, "{\"ok\":false}");
    };
    let Some(page) = last.document.pages().get(page_index.max(0) as usize) else {
        return make_jstring(&mut env, "{\"ok\":false}");
    };
    let scale = pixel_per_pt.clamp(0.25, 4.0) as f64;
    // Add a small padding margin so the caller's scratch ByteBuffer always fits
    // `typst_render::render`'s actual pixmap dimensions without rounding mismatch.
    let w = (page.frame.width().to_pt() * scale).ceil().max(1.0) as u32 + 8;
    let h = (page.frame.height().to_pt() * scale).ceil().max(1.0) as u32 + 8;
    let msg = format!("{{\"ok\":true,\"width\":{w},\"height\":{h}}}");
    make_jstring(&mut env, &msg)
}

/// Zero-copy rasterization into a caller-allocated direct `ByteBuffer` (RGBA8888).
/// Returns packed `(pixmap.width() << 32) | pixmap.height()` on success, or `0` on failure.
#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeRenderLivePageDirect(
    env: JNIEnv,
    _class: JClass,
    page_index: jint,
    pixel_per_pt: jfloat,
    dst_buffer: JByteBuffer,
) -> jlong {
    let Ok(dst_ptr) = env.get_direct_buffer_address(&dst_buffer) else {
        return 0;
    };
    let Ok(dst_cap) = env.get_direct_buffer_capacity(&dst_buffer) else {
        return 0;
    };
    let guard = match last_compiled().lock() {
        Ok(g) => g,
        Err(_) => return 0,
    };
    let Some(last) = guard.as_ref() else {
        return 0;
    };
    let Some(page) = last.document.pages().get(page_index.max(0) as usize) else {
        return 0;
    };

    let scale = pixel_per_pt.clamp(0.25, 4.0);
    let opts = typst_render::RenderOptions {
        pixel_per_pt: typst::utils::Scalar::new(scale as f64),
        render_bleed: false,
    };
    let pixmap = typst_render::render(page, &opts);
    let w = pixmap.width();
    let h = pixmap.height();
    let src = pixmap.data();
    if dst_cap < src.len() {
        return 0;
    }
    // SAFETY: `dst_ptr` is valid for `dst_cap >= src.len()` bytes for the duration of the JNI call.
    unsafe {
        std::ptr::copy_nonoverlapping(src.as_ptr(), dst_ptr, src.len());
    }
    ((w as jlong) << 32) | (h as jlong)
}

/// Compiles directly in RAM using `Source::replace` overlay (no disk write, no PDF serialization),
/// mirroring `typst.app/play/`'s instant live preview pipeline.
#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeCompileLive(
    mut env: JNIEnv,
    _class: JClass,
    project_dir: JString,
    main_file_rel: JString,
    active_file_rel: JString,
    active_content: JString,
    offline_only: jboolean,
) -> jstring {
    let start = Instant::now();
    let (root_str, main_rel, active_rel, content_str) = match (
        get_string(&mut env, &project_dir),
        get_string(&mut env, &main_file_rel),
        get_string(&mut env, &active_file_rel),
        get_string(&mut env, &active_content),
    ) {
        (Ok(r), Ok(m), Ok(a), Ok(c)) => (r, m, a, c),
        _ => {
            return make_jstring(
                &mut env,
                "{\"ok\":false,\"pageCount\":0,\"durationMs\":0,\"pageSizes\":[],\"pageHashes\":[],\"errors\":[{\"message\":\"Invalid JNI arguments\"}],\"warnings\":[]}",
            );
        }
    };

    let root_path = PathBuf::from(&root_str);
    let cache_dir = cache_dir_lock().read().map(|p| p.clone()).unwrap_or_default();

    // Update the edited file's Source strictly in RAM via Source::replace (preserves comemo cache)
    if let Ok(vpath) = VirtualPath::new(&active_rel) {
        let active_id = FileId::new(RootedPath::new(VirtualRoot::Project, vpath));
        if let Ok(abs_active) = active_id.vpath().realize(&root_path) {
            file_cache().update_live_overlay(abs_active, active_id, &content_str);
        }
    }

    let store_guard = match font_store().read() {
        Ok(g) => g,
        Err(_) => {
            return make_jstring(
                &mut env,
                "{\"ok\":false,\"pageCount\":0,\"durationMs\":0,\"pageSizes\":[],\"pageHashes\":[],\"errors\":[{\"message\":\"Font store lock poisoned\"}],\"warnings\":[]}",
            );
        }
    };

    let project_font_store = project_font_store(&store_guard, &root_path);
    let world = AndroidWorld::new(
        root_path.clone(),
        &main_rel,
        cache_dir.clone(),
        offline_only != 0,
        shared_library(),
        project_font_store.as_ref(),
        file_cache(),
    );

    let compiled = typst::compile::<PagedDocument>(&world);
    let warnings: Vec<DiagnosticJson> = compiled
        .warnings
        .iter()
        .map(|w| format_diagnostic(&world, w))
        .collect();

    let result = match compiled.output {
        Ok(document) => {
            let page_sizes: Vec<[f64; 2]> = document
                .pages()
                .iter()
                .map(|p| [p.frame.width().to_pt(), p.frame.height().to_pt()])
                .collect();
            let page_hashes: Vec<String> = document
                .pages()
                .iter()
                .map(|p| format!("{:032x}", typst::utils::hash128(&p.frame)))
                .collect();
            let page_count = page_sizes.len();
            if let Ok(mut guard) = last_compiled().lock() {
                *guard = Some(LastCompiled {
                    project_dir: root_path,
                    main_file: main_rel,
                    cache_dir,
                    document,
                });
            }
            LiveCompileResultJson {
                ok: true,
                page_count,
                duration_ms: start.elapsed().as_millis() as u64,
                page_sizes,
                page_hashes,
                errors: vec![],
                warnings,
            }
        }
        Err(errs) => LiveCompileResultJson {
            ok: false,
            page_count: 0,
            duration_ms: start.elapsed().as_millis() as u64,
            page_sizes: vec![],
            page_hashes: vec![],
            errors: errs.iter().map(|e| format_diagnostic(&world, e)).collect(),
            warnings,
        },
    };

    let json = serde_json::to_string(&result).unwrap_or_else(|_| "{\"ok\":false}".into());
    make_jstring(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeCompileToPdf(
    mut env: JNIEnv,
    _class: JClass,
    project_dir: JString,
    main_file: JString,
    output_pdf: JString,
    offline_only: jboolean,
) -> jstring {
    let start = Instant::now();

    let (root_str, main_str, out_str) = match (
        get_string(&mut env, &project_dir),
        get_string(&mut env, &main_file),
        get_string(&mut env, &output_pdf),
    ) {
        (Ok(r), Ok(m), Ok(o)) => (r, m, o),
        (r, m, o) => {
            let err_msg = r.err().or_else(|| m.err()).or_else(|| o.err()).unwrap_or_default();
            let res = CompileResultJson {
                ok: false,
                pdf_path: None,
                page_count: 0,
                duration_ms: start.elapsed().as_millis() as u64,
                errors: vec![DiagnosticJson {
                    file: None,
                    line: None,
                    column: None,
                    message: err_msg,
                    hints: vec![],
                }],
                warnings: vec![],
            };
            let json = serde_json::to_string(&res).unwrap_or_else(|_| "{\"ok\":false}".into());
            return make_jstring(&mut env, &json);
        }
    };

    let cache_dir = cache_dir_lock().read().map(|p| p.clone()).unwrap_or_default();
    let root_path = PathBuf::from(&root_str);
    let store_guard = match font_store().read() {
        Ok(g) => g,
        Err(_) => {
            return make_jstring(
                &mut env,
                "{\"ok\":false,\"errors\":[{\"message\":\"Font store lock poisoned\"}]}",
            );
        }
    };

    let project_font_store = project_font_store(&store_guard, &root_path);
    let world = AndroidWorld::new(
        root_path.clone(),
        &main_str,
        cache_dir.clone(),
        offline_only != 0,
        shared_library(),
        project_font_store.as_ref(),
        file_cache(),
    );

    let compiled = typst::compile::<PagedDocument>(&world);

    let warnings: Vec<DiagnosticJson> = compiled
        .warnings
        .iter()
        .map(|w| format_diagnostic(&world, w))
        .collect();

    let result = match compiled.output {
        Ok(document) => {
            let page_count = document.pages().len();
            match typst_pdf::pdf(&document, &Default::default()) {
                Ok(pdf_bytes) => {
                    let out_path = PathBuf::from(&out_str);
                    if let Some(parent) = out_path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    match fs::write(&out_path, pdf_bytes) {
                        Ok(()) => {
                            if let Ok(mut guard) = last_compiled().lock() {
                                *guard = Some(LastCompiled {
                                    project_dir: root_path,
                                    main_file: main_str,
                                    cache_dir,
                                    document,
                                });
                            }
                            CompileResultJson {
                                ok: true,
                                pdf_path: Some(out_str),
                                page_count,
                                duration_ms: start.elapsed().as_millis() as u64,
                                errors: vec![],
                                warnings,
                            }
                        }
                        Err(e) => CompileResultJson {
                            ok: false,
                            pdf_path: None,
                            page_count: 0,
                            duration_ms: start.elapsed().as_millis() as u64,
                            errors: vec![DiagnosticJson {
                                file: Some(out_str),
                                line: None,
                                column: None,
                                message: format!("Failed to write PDF: {e}"),
                                hints: vec![],
                            }],
                            warnings,
                        },
                    }
                }
                Err(pdf_errs) => CompileResultJson {
                    ok: false,
                    pdf_path: None,
                    page_count: 0,
                    duration_ms: start.elapsed().as_millis() as u64,
                    errors: pdf_errs
                        .iter()
                        .map(|e| format_diagnostic(&world, e))
                        .collect(),
                    warnings,
                },
            }
        }
        Err(errs) => CompileResultJson {
            ok: false,
            pdf_path: None,
            page_count: 0,
            duration_ms: start.elapsed().as_millis() as u64,
            errors: errs.iter().map(|e| format_diagnostic(&world, e)).collect(),
            warnings,
        },
    };

    let json = serde_json::to_string(&result).unwrap_or_else(|_| "{\"ok\":false}".into());
    make_jstring(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeJumpFromPdf(
    mut env: JNIEnv,
    _class: JClass,
    page_index: jint,
    x_pt: jdouble,
    y_pt: jdouble,
) -> jstring {
    let not_found = "{\"ok\":false}";
    let guard = match last_compiled().lock() {
        Ok(g) => g,
        Err(_) => return make_jstring(&mut env, not_found),
    };
    let Some(last) = guard.as_ref() else {
        return make_jstring(&mut env, not_found);
    };
    let page_idx = page_index.max(0) as usize;
    let Some(_page) = last.document.pages().get(page_idx) else {
        return make_jstring(&mut env, not_found);
    };
    let store_guard = match font_store().read() {
        Ok(g) => g,
        Err(_) => return make_jstring(&mut env, not_found),
    };

    let project_font_store = project_font_store(&store_guard, &last.project_dir);
    let world = AndroidWorld::new(
        last.project_dir.clone(),
        &last.main_file,
        last.cache_dir.clone(),
        true,
        shared_library(),
        project_font_store.as_ref(),
        file_cache(),
    );

    let click = Point::new(Abs::pt(x_pt), Abs::pt(y_pt));
    let Some(page_num) = std::num::NonZeroUsize::new(page_idx + 1) else {
        return make_jstring(&mut env, not_found);
    };
    let pos = PagedPosition {
        page: page_num,
        point: click,
    };
    let Some(jump) = typst_ide::jump_from_click(&world, &last.document, &pos) else {
        return make_jstring(&mut env, not_found);
    };

    let res = match jump {
        Jump::File(id, pos) => {
            let file_path = id.vpath().get_with_slash().to_string();
            let (line, col) = world
                .source(id)
                .ok()
                .map(|src| {
                    (
                        src.lines().byte_to_line(pos).map(|l| l + 1),
                        src.lines().byte_to_column(pos).map(|c| c + 1),
                    )
                })
                .unwrap_or((None, None));
            JumpToSourceJson {
                ok: true,
                file: Some(file_path),
                line,
                column: col,
            }
        }
        _ => JumpToSourceJson {
            ok: false,
            file: None,
            line: None,
            column: None,
        },
    };

    let json = serde_json::to_string(&res).unwrap_or_else(|_| not_found.into());
    make_jstring(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeJumpFromSource(
    mut env: JNIEnv,
    _class: JClass,
    file_rel: JString,
    line: jint,
    column: jint,
) -> jstring {
    let not_found = "{\"ok\":false}";
    let file_str = match get_string(&mut env, &file_rel) {
        Ok(s) => s,
        Err(_) => return make_jstring(&mut env, not_found),
    };
    let guard = match last_compiled().lock() {
        Ok(g) => g,
        Err(_) => return make_jstring(&mut env, not_found),
    };
    let Some(last) = guard.as_ref() else {
        return make_jstring(&mut env, not_found);
    };
    let store_guard = match font_store().read() {
        Ok(g) => g,
        Err(_) => return make_jstring(&mut env, not_found),
    };

    let project_font_store = project_font_store(&store_guard, &last.project_dir);
    let world = AndroidWorld::new(
        last.project_dir.clone(),
        &last.main_file,
        last.cache_dir.clone(),
        true,
        shared_library(),
        project_font_store.as_ref(),
        file_cache(),
    );

    let Ok(vpath) = VirtualPath::new(&file_str) else {
        return make_jstring(&mut env, not_found);
    };
    let id = FileId::new(RootedPath::new(VirtualRoot::Project, vpath));
    let Ok(src) = world.source(id) else {
        return make_jstring(&mut env, not_found);
    };
    let line_idx = (line - 1).max(0) as usize;
    let col_idx = (column - 1).max(0) as usize;
    let Some(cursor) = src.lines().line_column_to_byte(line_idx, col_idx) else {
        return make_jstring(&mut env, not_found);
    };

    let positions = typst_ide::jump_from_cursor(&last.document, &src, cursor);
    let Some(pos) = positions.into_iter().next() else {
        return make_jstring(&mut env, not_found);
    };

    let res = JumpToPdfJson {
        ok: true,
        page: Some(pos.page.get().saturating_sub(1)),
        x_pt: Some(pos.point.x.to_pt()),
        y_pt: Some(pos.point.y.to_pt()),
    };
    let json = serde_json::to_string(&res).unwrap_or_else(|_| not_found.into());
    make_jstring(&mut env, &json)
}
