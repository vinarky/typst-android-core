mod world;

use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;

use jni::objects::{JClass, JString};
use jni::sys::jstring;
use jni::JNIEnv;
use serde::Serialize;
use typst::diag::SourceDiagnostic;
use typst::layout::PagedDocument;
use typst::syntax::Span;
use typst::World;

use crate::world::{AndroidWorld, FontStore};

static FONT_STORE: OnceLock<FontStore> = OnceLock::new();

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

fn get_or_init_fonts(extra_dirs: &[PathBuf]) -> &'static FontStore {
    FONT_STORE.get_or_init(|| FontStore::load(extra_dirs))
}

fn format_diagnostic(world: &AndroidWorld<'_>, diag: &SourceDiagnostic) -> DiagnosticJson {
    let span: Span = diag.span;
    let (file, line, column) = if let Some(id) = span.id() {
        let path_str = id.vpath().as_rooted_path().to_string_lossy().into_owned();
        let (ln, col) = world
            .source(id)
            .ok()
            .and_then(|src| src.range(span))
            .and_then(|range| {
                world.source(id).ok().map(|src| {
                    let line_idx = src.lines().byte_to_line(range.start);
                    let col_idx = src.lines().byte_to_column(range.start);
                    (line_idx.map(|l| l + 1), col_idx.map(|c| c + 1))
                })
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
        hints: diag.hints.iter().map(|h| h.to_string()).collect(),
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
    fonts_dir: JString,
) -> jstring {
    let dir_str = get_string(&mut env, &fonts_dir).unwrap_or_default();
    let mut dirs = Vec::new();
    if !dir_str.is_empty() {
        dirs.push(PathBuf::from(dir_str));
    }
    let store = get_or_init_fonts(&dirs);
    let msg = format!("{{\"ok\":true,\"fonts\":{}}}", store.fonts.len());
    make_jstring(&mut env, &msg)
}

#[no_mangle]
pub extern "system" fn Java_com_vinarky_typst_TypstEngine_nativeCompileToPdf(
    mut env: JNIEnv,
    _class: JClass,
    project_dir: JString,
    main_file: JString,
    output_pdf: JString,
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

    let font_store = get_or_init_fonts(&[]);
    let world = AndroidWorld::new(PathBuf::from(&root_str), &main_str, font_store);
    let compiled = typst::compile::<PagedDocument>(&world);

    let warnings: Vec<DiagnosticJson> = compiled
        .warnings
        .iter()
        .map(|w| format_diagnostic(&world, w))
        .collect();

    let result = match compiled.output {
        Ok(document) => {
            let page_count = document.pages.len();
            match typst_pdf::pdf(&document, &Default::default()) {
                Ok(pdf_bytes) => {
                    let out_path = PathBuf::from(&out_str);
                    if let Some(parent) = out_path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    match fs::write(&out_path, pdf_bytes) {
                        Ok(()) => CompileResultJson {
                            ok: true,
                            pdf_path: Some(out_str),
                            page_count,
                            duration_ms: start.elapsed().as_millis() as u64,
                            errors: vec![],
                            warnings,
                        },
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
