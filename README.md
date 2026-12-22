# typst-android-core

Full-native Rust JNI engine around **Typst 0.15.1** for Android (`arm64-v8a`), built as `libtypst_android.so`.

## Features (`v0.4.2`)

- **In-process compilation** with persistent `FontStore` & `FileCache` (mtime + length validated) for fast incremental updates.
- **Project > global > system > embedded font precedence**, with recursive project font discovery and live reload of global fonts.
- **Font discovery and validation JNI APIs** for building native font pickers and checking uploaded font files.
- **`@preview/*` package resolver** via pure-Rust HTTPS (`ureq` + `rustls`, no OpenSSL required) with atomic cache extraction and `offlineOnly` mode.
- **Bidirectional PDF ↔ Source jump** powered by official `typst-ide` (`jump_from_click` / `jump_from_cursor`).
- **Structured JSON diagnostics** (file, line, column, message, hints).

## JNI API (`com.vinarky.typst.TypstEngine`)

- `nativeVersion(): String`
- `nativeInit(cacheDir: String, fontsDir: String): String`
- `nativeReloadFonts(fontsDir: String): String`
- `nativeListFonts(projectDir: String): String` — returns font faces with family, variant, source and file path.
- `nativeValidateFont(fontPath: String): String` — validates a font file and returns its face count.
- `nativeClearCache(clearPackages: Boolean): String`
- `nativeCompileToPdf(projectDir: String, mainFile: String, outputPdf: String, offlineOnly: Boolean): String`
- `nativeJumpFromPdf(pageIndex: Int, xPt: Double, yPt: Double): String` — returns `{ ok, file, line, column }`
- `nativeJumpFromSource(fileRel: String, line: Int, column: Int): String` — returns `{ ok, page, xPt, yPt }` (`page` is 0-indexed for PDFium)
