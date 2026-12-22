# typst-android-core

Lightweight Rust JNI wrapper around **Typst 0.15.1** for Android (`arm64-v8a`), built as `libtypst_android.so`.

## JNI API (`com.vinarky.typst.TypstEngine`)

- `nativeVersion(): String` — returns the bundled Typst version (`"0.15.1"`).
- `nativeInit(fontsDir: String): String` — loads embedded Typst fonts plus optional extra font directory into an in-memory cache; returns JSON `{"ok":true,"fonts":<count>}`.
- `nativeCompileToPdf(projectDir: String, mainFile: String, outputPdf: String): String` — compiles `mainFile` relative to `projectDir` into `outputPdf`; returns JSON `{ ok, pdfPath, pageCount, durationMs, errors[], warnings[] }`.

## Roadmap

- **v0.1.0 (MVP):** Embedded fonts, `World` over local project directory, structured diagnostics, `arm64-v8a` GitHub Actions release build.
- **v0.2.0:** `@preview/*` package download & local cache + Android system fonts.
- **v0.3.0:** Native PDF ↔ Source jump (`jumpFromPdf` / `jumpFromSource`).
