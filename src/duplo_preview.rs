//! Read-only Duplo migration preview (`--duplo-preview`).
//!
//! Invocation:
//! `discord-downloader --duplo-preview <file>... [--duplo-preview-threshold <0.0..=1.0>]`
//! (the `--duplo-preview-threshold=<value>` form is also accepted, and `--`
//! makes every following argument a path). The preview runs before settings
//! or runtime initialization, reads only the explicitly listed local files,
//! writes no output or catalog files, and prints one deterministic JSON
//! object to stdout mirroring the input order.
//!
//! GIF and WebP inputs are excluded, exactly as in production: they are
//! rejected by file extension and by guessed/decoded format, whatever the
//! underlying bytes are. Each successfully decoded image is hashed with
//! the same Rust dHash used by the downloader
//! ([`crate::downloads::duplo_hash`]). Inputs are compared
//! in order against earlier non-duplicate ("canonical") hashes only, mirroring
//! the production filter in `downloads.rs`: an input is a duplicate candidate
//! iff its best (smallest) normalized score to a canonical hash satisfies
//! `score < threshold` (strict), where the score is
//! `differing_hash_bits / 64.0`. Because the preview runs before settings are
//! loaded, it cannot read the configured `duploThreshold`; it uses
//! [`DEFAULT_PREVIEW_THRESHOLD`] unless `--duplo-preview-threshold` overrides
//! it. Decoding is bounded by file-size, dimension, pixel-count, and
//! allocation limits (see the `MAX_*` constants) so a hostile or corrupt
//! image cannot force an unbounded allocation.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail};
use serde::Serialize;

/// Preview default duplicate threshold (see module docs). This mirrors
/// the production default (`duplo_threshold` in `config.rs`, `0.0`):
/// production compares with `score < duplo_threshold` too, and settings
/// are intentionally not loaded for a preview.
pub const DEFAULT_PREVIEW_THRESHOLD: f64 = 0.0;

/// Maximum accepted input file size in bytes.
pub const MAX_PREVIEW_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum accepted image width/height in pixels.
pub const MAX_IMAGE_DIMENSION: u32 = 16_384;
/// Maximum accepted total pixel count (`width * height`).
pub const MAX_IMAGE_PIXELS: u64 = 32_000_000;
/// Maximum decoder allocation budget passed to `image::Limits`.
pub const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;

const THRESHOLD_SEMANTICS: &str = "duplicate candidate iff best score to an earlier canonical hash is < threshold (strict); score = differing dHash bits / 64.0";

/// Parsed `--duplo-preview` arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewArgs {
    pub threshold: f64,
    pub paths: Vec<PathBuf>,
}

/// Per-input classification in the preview report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewStatus {
    Ok,
    Missing,
    Unsupported,
    Invalid,
    Unreadable,
    TooLarge,
}

/// One input entry, in the exact order the paths were given.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreviewInput {
    pub index: usize,
    pub path: String,
    pub status: PreviewStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nearest_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nearest_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Deterministic preview report. Field order is the JSON emission order.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreviewReport {
    pub version: u32,
    pub threshold: f64,
    pub threshold_semantics: &'static str,
    pub total: usize,
    pub ok: usize,
    pub missing: usize,
    pub unsupported: usize,
    pub invalid: usize,
    pub unreadable: usize,
    pub too_large: usize,
    pub duplicate_candidates: usize,
    pub inputs: Vec<PreviewInput>,
}

impl PreviewReport {
    pub fn to_json_string(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }
}

/// Parse `--duplo-preview` from raw process arguments (excluding argv[0]).
/// The flag is only honoured as the very first argument; anywhere else it
/// is left for normal startup. Returns `Ok(None)` when this is not a
/// preview invocation. A preview invocation requires at least one file.
pub fn parse_preview_args<I>(args: I) -> anyhow::Result<Option<PreviewArgs>>
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    if args.first().and_then(|arg| arg.to_str()) != Some("--duplo-preview") {
        return Ok(None);
    }
    let mut only_paths = false;
    let mut threshold = DEFAULT_PREVIEW_THRESHOLD;
    let mut paths = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let arg = &args[i];
        let text = arg.to_str();
        if only_paths {
            paths.push(PathBuf::from(arg));
            i += 1;
            continue;
        }
        match text {
            Some("--duplo-preview") => {}
            Some("--") => only_paths = true,
            Some("--duplo-preview-threshold") => {
                let Some(value) = args.get(i + 1).and_then(|value| value.to_str()) else {
                    bail!("--duplo-preview-threshold requires a value in 0.0..=1.0");
                };
                threshold = parse_threshold(value)?;
                i += 1;
            }
            Some(value) if value.starts_with("--duplo-preview-threshold=") => {
                threshold = parse_threshold(&value["--duplo-preview-threshold=".len()..])?;
            }
            _ => paths.push(PathBuf::from(arg)),
        }
        i += 1;
    }
    if paths.is_empty() {
        bail!("--duplo-preview requires at least one file");
    }
    Ok(Some(PreviewArgs { threshold, paths }))
}

fn parse_threshold(value: &str) -> anyhow::Result<f64> {
    // Deliberately do not echo the supplied value back in the error: it
    // may be arbitrary hostile input and must not land in logs/output.
    let threshold: f64 = value.parse().map_err(|_| {
        anyhow!("invalid --duplo-preview-threshold value (expected a finite value in 0.0..=1.0)")
    })?;
    if !threshold.is_finite() || !(0.0..=1.0).contains(&threshold) {
        bail!("invalid --duplo-preview-threshold value (expected a finite value in 0.0..=1.0)");
    }
    Ok(threshold)
}

/// Run the preview and print the deterministic JSON report to stdout.
/// Missing/invalid inputs are reported per-input; they do not stop the scan.
pub fn run(args: PreviewArgs) -> anyhow::Result<()> {
    let report = preview(&args.paths, args.threshold);
    // Never panic on a closed pipe (`| head`): report the write error.
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{}", report.to_json_string()?)?;
    Ok(())
}

/// Scan `paths` in order and build the report. Reads only the listed files;
/// writes nothing (no catalogs, no output files).
pub fn preview(paths: &[PathBuf], threshold: f64) -> PreviewReport {
    let mut report = PreviewReport {
        version: 1,
        threshold,
        threshold_semantics: THRESHOLD_SEMANTICS,
        total: paths.len(),
        ok: 0,
        missing: 0,
        unsupported: 0,
        invalid: 0,
        unreadable: 0,
        too_large: 0,
        duplicate_candidates: 0,
        inputs: Vec::with_capacity(paths.len()),
    };
    // Earlier non-duplicate ("canonical") hashes, in input order. Mirroring
    // the production filter, duplicate candidates are never added here.
    let mut canonical: Vec<(usize, Vec<u8>)> = Vec::new();

    for (index, path) in paths.iter().enumerate() {
        let shown = path.to_string_lossy().into_owned();
        match load_hash(path) {
            Ok(hash) => {
                let mut nearest: Option<(usize, f64)> = None;
                for (other_index, other_hash) in &canonical {
                    let score = crate::downloads::duplo_score(&hash, other_hash);
                    if nearest.is_none_or(|(_, best)| score < best) {
                        nearest = Some((*other_index, score));
                    }
                }
                // Strict `<`, exactly as in downloads.rs.
                let duplicate = nearest.filter(|(_, score)| *score < threshold);
                let mut input = PreviewInput {
                    index,
                    path: shown,
                    status: PreviewStatus::Ok,
                    hash: Some(hex::encode(&hash)),
                    duplicate_of: None,
                    score: None,
                    nearest_index: None,
                    nearest_score: None,
                    error: None,
                };
                if let Some((nearest_index, nearest_score)) = nearest {
                    input.nearest_index = Some(nearest_index);
                    input.nearest_score = Some(nearest_score);
                }
                if let Some((duplicate_of, score)) = duplicate {
                    input.duplicate_of = Some(duplicate_of);
                    input.score = Some(score);
                    report.duplicate_candidates += 1;
                } else {
                    canonical.push((index, hash));
                }
                report.ok += 1;
                report.inputs.push(input);
            }
            Err((status, error)) => {
                match status {
                    PreviewStatus::Missing => report.missing += 1,
                    PreviewStatus::Unsupported => report.unsupported += 1,
                    PreviewStatus::Invalid => report.invalid += 1,
                    PreviewStatus::Unreadable => report.unreadable += 1,
                    PreviewStatus::TooLarge => report.too_large += 1,
                    PreviewStatus::Ok => unreachable!("load_hash never fails with Ok"),
                }
                report.inputs.push(PreviewInput {
                    index,
                    path: shown,
                    status,
                    hash: None,
                    duplicate_of: None,
                    score: None,
                    nearest_index: None,
                    nearest_score: None,
                    error: Some(error),
                });
            }
        }
    }
    report
}

fn bounded_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    limits
}

fn classify_io_error(error: &io::Error) -> (PreviewStatus, String) {
    let status = if error.kind() == io::ErrorKind::NotFound {
        PreviewStatus::Missing
    } else {
        PreviewStatus::Unreadable
    };
    (status, error.to_string())
}

fn classify_image_error(error: image::ImageError) -> (PreviewStatus, String) {
    let status = match &error {
        image::ImageError::Unsupported(_) => PreviewStatus::Unsupported,
        image::ImageError::Limits(_) => PreviewStatus::TooLarge,
        image::ImageError::IoError(inner) if inner.kind() == io::ErrorKind::NotFound => {
            PreviewStatus::Missing
        }
        image::ImageError::IoError(_) => PreviewStatus::Unreadable,
        // Decoding (corrupt/truncated/recognized-but-broken) and every other
        // decoder-side failure is an invalid input for preview purposes.
        _ => PreviewStatus::Invalid,
    };
    (status, error.to_string())
}

fn bounded_reader<'a>(
    bytes: &'a [u8],
    path: &Path,
) -> Result<image::ImageReader<Cursor<&'a [u8]>>, (PreviewStatus, String)> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| classify_io_error(&error))?;
    // Preserve `ImageReader::open`'s extension-based format inference for
    // the case where magic-byte guessing found nothing (e.g. a corrupt
    // `.png` is Invalid, while an unrecognised extension stays
    // Unsupported).
    if reader.format().is_none() {
        if let Ok(format) = image::ImageFormat::from_path(path) {
            reader.set_format(format);
        }
    }
    reader.limits(bounded_limits());
    Ok(reader)
}

/// Production excludes GIF/WebP from the duplicate filter
/// (`ext != ".gif" && ext != ".webp"` in `downloads.rs`); the preview does
/// the same, case-insensitively.
fn has_excluded_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("gif") || extension.eq_ignore_ascii_case("webp")
        })
}

fn is_excluded_format(format: Option<image::ImageFormat>) -> bool {
    matches!(
        format,
        Some(image::ImageFormat::Gif) | Some(image::ImageFormat::WebP)
    )
}

fn dimensions_exceed(width: u32, height: u32) -> bool {
    width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
}

/// Load one file under the preview bounds and return its dHash bytes.
/// Never writes to the file or anywhere else.
fn load_hash(path: &Path) -> Result<Vec<u8>, (PreviewStatus, String)> {
    // Open the file exactly once and work from that handle, then decode
    // from an in-memory bounded copy. Reopening by path (metadata, header,
    // decode) would let the file be swapped between checks (TOCTOU).
    let mut file = File::open(path).map_err(|error| classify_io_error(&error))?;
    let metadata = file.metadata().map_err(|error| classify_io_error(&error))?;
    if !metadata.is_file() {
        return Err((
            PreviewStatus::Unreadable,
            "path is not a regular file".to_string(),
        ));
    }
    if metadata.len() > MAX_PREVIEW_FILE_BYTES {
        return Err((
            PreviewStatus::TooLarge,
            format!("file size exceeds preview limit ({MAX_PREVIEW_FILE_BYTES} bytes)"),
        ));
    }
    if has_excluded_extension(path) {
        return Err((
            PreviewStatus::Unsupported,
            "GIF/WebP images are excluded from the Duplo preview".to_string(),
        ));
    }

    // Bounded read into a buffer (one extra byte detects growth past the
    // metadata size) before any decoding happens.
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_PREVIEW_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| classify_io_error(&error))?;
    if bytes.len() as u64 > MAX_PREVIEW_FILE_BYTES {
        return Err((
            PreviewStatus::TooLarge,
            format!("file size exceeds preview limit ({MAX_PREVIEW_FILE_BYTES} bytes)"),
        ));
    }

    // Header-only pass first: reject excluded formats and oversized/zero
    // dimensions before any full decode allocation happens. The reader
    // runs over the in-memory buffer, not the path, so it cannot observe
    // a different file than the one measured above.
    let header_reader = bounded_reader(&bytes, path)?;
    if is_excluded_format(header_reader.format()) {
        return Err((
            PreviewStatus::Unsupported,
            "GIF/WebP images are excluded from the Duplo preview".to_string(),
        ));
    }
    let (width, height) = header_reader
        .into_dimensions()
        .map_err(classify_image_error)?;
    if width == 0 || height == 0 {
        return Err((
            PreviewStatus::Invalid,
            format!("image has zero dimensions ({width}x{height})"),
        ));
    }
    if dimensions_exceed(width, height) {
        return Err((
            PreviewStatus::TooLarge,
            format!(
                "image dimensions {width}x{height} exceed preview limits \
                 ({MAX_IMAGE_DIMENSION}px per side, {MAX_IMAGE_PIXELS} pixels)"
            ),
        ));
    }

    let decoded = bounded_reader(&bytes, path)?
        .decode()
        .map_err(classify_image_error)?;
    if dimensions_exceed(decoded.width(), decoded.height()) {
        return Err((
            PreviewStatus::TooLarge,
            format!(
                "decoded dimensions {}x{} exceed preview limits",
                decoded.width(),
                decoded.height()
            ),
        ));
    }
    Ok(crate::downloads::duplo_hash(&decoded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::fs;
    use std::io::Write as _;

    fn gradient(reverse: bool) -> image::DynamicImage {
        let mut img = image::RgbaImage::new(32, 32);
        for (x, _y, pixel) in img.enumerate_pixels_mut() {
            let v = if reverse {
                255u8.saturating_sub((x * 8) as u8)
            } else {
                (x * 8) as u8
            };
            *pixel = image::Rgba([v, v, v, 255]);
        }
        image::DynamicImage::ImageRgba8(img)
    }

    fn write_png(path: &Path, reverse: bool) {
        gradient(reverse)
            .save_with_format(path, image::ImageFormat::Png)
            .expect("write synthetic png");
    }

    fn os_args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn duplo_preview_duplicate_vs_distinct_images() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("a.png");
        let a_copy = dir.path().join("a-copy.png");
        let distinct = dir.path().join("distinct.png");
        write_png(&a, false);
        fs::copy(&a, &a_copy).expect("copy fixture");
        write_png(&distinct, true);

        // Explicit positive threshold: the production-matching default is
        // 0.0, which (strict `<`) would never flag even an exact copy.
        let report = preview(&[a.clone(), a_copy.clone(), distinct.clone()], 0.1);

        assert_eq!(report.total, 3);
        assert_eq!(report.ok, 3);
        assert_eq!(report.duplicate_candidates, 1);
        assert_eq!(report.inputs.len(), 3);
        // Input order is mirrored exactly.
        assert_eq!(report.inputs[0].index, 0);
        assert_eq!(report.inputs[0].path, a.to_string_lossy());
        assert_eq!(report.inputs[1].path, a_copy.to_string_lossy());
        assert_eq!(report.inputs[2].path, distinct.to_string_lossy());
        for input in &report.inputs {
            assert_eq!(input.status, PreviewStatus::Ok, "{input:?}");
            assert_eq!(input.hash.as_deref().map(str::len), Some(16), "{input:?}");
        }
        // Exact copy: same hash, duplicate of the first input with score 0.
        assert_eq!(report.inputs[0].hash, report.inputs[1].hash);
        assert_eq!(report.inputs[1].duplicate_of, Some(0));
        assert_eq!(report.inputs[1].score, Some(0.0));
        // Distinct (reversed gradient): not a duplicate of anything.
        assert_ne!(report.inputs[0].hash, report.inputs[2].hash);
        assert_eq!(report.inputs[2].duplicate_of, None);
        assert_eq!(report.inputs[2].nearest_index, Some(0));
        assert!(
            report.inputs[2].nearest_score.expect("nearest score") >= 0.1,
            "distinct image unexpectedly within preview threshold: {:?}",
            report.inputs[2]
        );
    }

    #[test]
    fn duplo_preview_missing_invalid_unsupported_unreadable_do_not_stop_scan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing.png");
        let garbage_png = dir.path().join("garbage.png");
        fs::write(&garbage_png, b"this is not a png at all").expect("write garbage");
        let notes = dir.path().join("notes.txt");
        fs::write(&notes, b"plain text, not an image").expect("write text");
        let subdir = dir.path().join("a-directory");
        fs::create_dir(&subdir).expect("subdir");
        let valid = dir.path().join("valid.png");
        write_png(&valid, false);

        let paths = vec![missing, garbage_png, notes, subdir, valid];
        let report = preview(&paths, DEFAULT_PREVIEW_THRESHOLD);

        assert_eq!(report.total, 5);
        let statuses: Vec<PreviewStatus> = report.inputs.iter().map(|input| input.status).collect();
        assert_eq!(
            statuses,
            vec![
                PreviewStatus::Missing,
                PreviewStatus::Invalid,
                PreviewStatus::Unsupported,
                PreviewStatus::Unreadable,
                PreviewStatus::Ok,
            ]
        );
        assert_eq!(report.missing, 1);
        assert_eq!(report.invalid, 1);
        assert_eq!(report.unsupported, 1);
        assert_eq!(report.unreadable, 1);
        assert_eq!(report.ok, 1);
        for (input, path) in report.inputs.iter().zip(paths.iter()) {
            assert_eq!(input.path, path.to_string_lossy(), "order not mirrored");
        }
        for input in report
            .inputs
            .iter()
            .filter(|input| input.status != PreviewStatus::Ok)
        {
            assert!(input.hash.is_none(), "{input:?}");
            assert!(
                input.error.as_deref().is_some_and(|e| !e.is_empty()),
                "{input:?}"
            );
        }
        // The valid image after the failures was still processed.
        assert!(report.inputs[4].hash.is_some());
    }

    #[test]
    fn duplo_preview_repeatable_and_preserves_input_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        write_png(&a, false);
        write_png(&b, true);
        let paths = vec![a.clone(), b.clone(), dir.path().join("missing.png")];

        let bytes_before: Vec<Vec<u8>> = paths[..2]
            .iter()
            .map(|path| fs::read(path).expect("read fixture"))
            .collect();
        let entries_before: BTreeSet<String> = fs::read_dir(dir.path())
            .expect("list dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();

        let first = preview(&paths, DEFAULT_PREVIEW_THRESHOLD);
        let second = preview(&paths, DEFAULT_PREVIEW_THRESHOLD);

        assert_eq!(first, second, "repeat scan diverged");
        assert_eq!(
            first.to_json_string().expect("json"),
            second.to_json_string().expect("json"),
            "repeat JSON diverged"
        );
        for (path, before) in paths[..2].iter().zip(bytes_before.iter()) {
            assert_eq!(
                &fs::read(path).expect("read fixture after"),
                before,
                "input bytes changed"
            );
        }
        let entries_after: BTreeSet<String> = fs::read_dir(dir.path())
            .expect("list dir after")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(entries_before, entries_after, "preview wrote files");
    }

    #[test]
    fn duplo_preview_json_is_deterministic_and_mirrors_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let distinct = dir.path().join("z-distinct.png");
        let first = dir.path().join("a-first.png");
        let copy = dir.path().join("m-copy.png");
        write_png(&distinct, true);
        write_png(&first, false);
        fs::copy(&first, &copy).expect("copy fixture");
        let paths = vec![
            distinct.clone(),
            dir.path().join("missing.png"),
            first.clone(),
            copy.clone(),
        ];

        let report = preview(&paths, 0.1);
        let json1 = report.to_json_string().expect("json");
        let json2 = report.to_json_string().expect("json");
        assert_eq!(json1, json2);

        let value: serde_json::Value = serde_json::from_str(&json1).expect("parse json");
        assert_eq!(value["version"], 1);
        assert_eq!(value["total"], 4);
        assert_eq!(value["duplicate_candidates"], 1);
        let inputs = value["inputs"].as_array().expect("inputs array");
        let echoed: Vec<&str> = inputs
            .iter()
            .map(|input| input["path"].as_str().expect("path string"))
            .collect();
        let expected: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            echoed,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(inputs[1]["status"], "missing");
        assert_eq!(inputs[3]["status"], "ok");
        assert_eq!(inputs[3]["duplicate_of"], 2);
        assert_eq!(inputs[3]["score"], 0.0);
        let hash = inputs[2]["hash"].as_str().expect("hash");
        assert_eq!(hash.len(), 16);
        assert!(
            hash.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn duplo_preview_bounded_decoding_rejects_oversized_inputs() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Oversized dimensions in an otherwise valid PNG header/body.
        let wide = dir.path().join("too-wide.png");
        let mut img = image::RgbaImage::new(MAX_IMAGE_DIMENSION + 1, 1);
        for pixel in img.pixels_mut() {
            *pixel = image::Rgba([255, 255, 255, 255]);
        }
        image::DynamicImage::ImageRgba8(img)
            .save_with_format(&wide, image::ImageFormat::Png)
            .expect("write wide png");

        // Oversized file size (sparse): rejected before any decode attempt.
        let huge = dir.path().join("huge.png");
        {
            let mut file = fs::File::create(&huge).expect("create huge");
            file.set_len(MAX_PREVIEW_FILE_BYTES + 1).expect("set len");
            file.write_all(b"\x89PNG").expect("signature");
        }

        let report = preview(&[wide, huge], DEFAULT_PREVIEW_THRESHOLD);
        assert_eq!(report.too_large, 2, "{report:?}");
        assert_eq!(report.inputs[0].status, PreviewStatus::TooLarge);
        assert_eq!(report.inputs[1].status, PreviewStatus::TooLarge);
        assert!(report.inputs.iter().all(|input| input.hash.is_none()));
    }

    #[test]
    fn duplo_preview_threshold_semantics_are_strict_less_than() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("a.png");
        let copy = dir.path().join("copy.png");
        let distinct = dir.path().join("distinct.png");
        write_png(&a, false);
        fs::copy(&a, &copy).expect("copy fixture");
        write_png(&distinct, true);
        let paths = vec![a, copy, distinct];

        // Mirrors downloads.rs (`score < threshold`): threshold 0.0 never
        // flags anything, not even an exact copy with score 0.0.
        let zero = preview(&paths, 0.0);
        assert_eq!(zero.duplicate_candidates, 0, "{zero:?}");
        assert_eq!(zero.inputs[1].duplicate_of, None);
        assert_eq!(zero.inputs[1].nearest_score, Some(0.0));

        // A threshold exactly equal to a score does not flag it either.
        let score = *zero.inputs[2]
            .nearest_score
            .as_ref()
            .expect("nearest score");
        let exact = preview(&paths, score);
        assert_eq!(exact.inputs[2].duplicate_of, None, "{exact:?}");

        // Any positive threshold flags the exact copy (score 0.0).
        let positive = preview(&paths, 0.1);
        assert_eq!(positive.inputs[1].duplicate_of, Some(0));

        // The preview default mirrors the production default of 0.0, so it
        // flags nothing (strict `<` against a score of 0.0).
        assert_eq!(DEFAULT_PREVIEW_THRESHOLD, 0.0);
        let defaulted = preview(&paths, DEFAULT_PREVIEW_THRESHOLD);
        assert_eq!(defaulted.duplicate_candidates, 0, "{defaulted:?}");
    }

    #[test]
    fn duplo_preview_parse_args() {
        assert_eq!(
            parse_preview_args(os_args(&["--no-gui"])).expect("parse"),
            None
        );
        assert_eq!(parse_preview_args(os_args(&[])).expect("parse"), None);

        // The flag is only honoured as the very first argument; a later
        // occurrence (e.g. after a settings positional) is not preview mode.
        for not_first in [
            ["dir/settings", "--duplo-preview", "a.png"].as_slice(),
            ["--no-gui", "--duplo-preview", "a.png"].as_slice(),
            ["--", "--duplo-preview", "a.png"].as_slice(),
        ] {
            assert_eq!(
                parse_preview_args(os_args(not_first)).expect("parse"),
                None,
                "accepted non-first --duplo-preview in {not_first:?}"
            );
        }

        let parsed = parse_preview_args(os_args(&[
            "--duplo-preview",
            "a.png",
            "--duplo-preview-threshold=0.25",
            "b.png",
        ]))
        .expect("parse preview")
        .expect("preview args");
        assert_eq!(parsed.threshold, 0.25);
        assert_eq!(
            parsed.paths,
            vec![PathBuf::from("a.png"), PathBuf::from("b.png")]
        );

        // `--` is preserved as the separator: everything after it is a
        // path, even things that look like flags.
        let parsed = parse_preview_args(os_args(&[
            "--duplo-preview",
            "--duplo-preview-threshold",
            "0.5",
            "--",
            "--weird-name.png",
            "--duplo-preview-threshold=0.9",
        ]))
        .expect("parse preview")
        .expect("preview args");
        assert_eq!(parsed.threshold, 0.5);
        assert_eq!(
            parsed.paths,
            vec![
                PathBuf::from("--weird-name.png"),
                PathBuf::from("--duplo-preview-threshold=0.9"),
            ]
        );

        // No threshold flag: the preview default is the production default.
        let parsed = parse_preview_args(os_args(&["--duplo-preview", "a.png"]))
            .expect("parse preview")
            .expect("preview args");
        assert_eq!(parsed.threshold, DEFAULT_PREVIEW_THRESHOLD);
        assert_eq!(parsed.threshold, 0.0);
        assert_eq!(parsed.paths, vec![PathBuf::from("a.png")]);

        // At least one file is required.
        for no_file in [
            ["--duplo-preview"].as_slice(),
            ["--duplo-preview", "--"].as_slice(),
            ["--duplo-preview", "--duplo-preview-threshold=0.5"].as_slice(),
            ["--duplo-preview", "--duplo-preview-threshold", "0.5", "--"].as_slice(),
        ] {
            assert!(
                parse_preview_args(os_args(no_file)).is_err(),
                "accepted preview with no file: {no_file:?}"
            );
        }

        for bad in [
            "--duplo-preview-threshold=abc",
            "--duplo-preview-threshold=NaN",
            "--duplo-preview-threshold=1.5",
            "--duplo-preview-threshold=-0.1",
            "--duplo-preview-threshold=SECRET-BAD-VALUE-XYZ",
        ] {
            let error = parse_preview_args(os_args(&["--duplo-preview", bad, "a.png"]))
                .expect_err("accepted bad threshold");
            // The malformed value itself must not be echoed back.
            let value = bad
                .strip_prefix("--duplo-preview-threshold=")
                .expect("prefix");
            assert!(
                !error.to_string().contains(value),
                "error echoed malformed threshold {value:?}: {error}"
            );
        }
        assert!(
            parse_preview_args(os_args(&[
                "--duplo-preview",
                "a.png",
                "--duplo-preview-threshold",
            ]))
            .is_err(),
            "accepted missing threshold value"
        );
    }

    #[test]
    fn duplo_preview_gif_webp_excluded_by_extension_and_format() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Rejected by extension, whatever the bytes are (valid PNG here),
        // including upper-case extensions.
        let gif_ext = dir.path().join("anim.gif");
        write_png(&gif_ext, false);
        let webp_ext = dir.path().join("photo.webp");
        write_png(&webp_ext, false);
        let gif_upper = dir.path().join("still.GIF");
        write_png(&gif_upper, false);
        let webp_upper = dir.path().join("still.WEBP");
        write_png(&webp_upper, false);

        // Rejected by guessed format, whatever the name is: real GIF bytes
        // and a WebP RIFF header under `.png` names.
        let disguised_gif = dir.path().join("actually-gif.png");
        gradient(false)
            .save_with_format(&disguised_gif, image::ImageFormat::Gif)
            .expect("write synthetic gif");
        let disguised_webp = dir.path().join("actually-webp.png");
        fs::write(&disguised_webp, b"RIFF\x04\x00\x00\x00WEBPVP8 ").expect("write webp header");

        let valid = dir.path().join("valid.png");
        write_png(&valid, false);

        let paths = vec![
            gif_ext,
            webp_ext,
            gif_upper,
            webp_upper,
            disguised_gif,
            disguised_webp,
            valid,
        ];
        let report = preview(&paths, DEFAULT_PREVIEW_THRESHOLD);

        assert_eq!(report.total, 7, "{report:?}");
        assert_eq!(report.unsupported, 6, "{report:?}");
        assert_eq!(report.ok, 1, "{report:?}");
        for input in &report.inputs[..6] {
            assert_eq!(input.status, PreviewStatus::Unsupported, "{input:?}");
            assert!(input.hash.is_none(), "{input:?}");
        }
        assert_eq!(
            report.inputs[6].status,
            PreviewStatus::Ok,
            "{:?}",
            report.inputs[6]
        );
        assert!(report.inputs[6].hash.is_some());
    }
}
