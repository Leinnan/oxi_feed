//! Runtime assets embedded into the binary at build time.
//!
//! Templates and static files ship inside the executable, so a deployment
//! only needs the binary itself. `OXI_FEED_TEMPLATE_DIR` and
//! `OXI_FEED_STATIC_DIR` remain available as filesystem overrides for
//! development.

use std::{collections::HashMap, sync::LazyLock};

use include_dir::{Dir, DirEntry, File, include_dir};

/// Tera templates, embedded from `src/templates`.
pub static TEMPLATES: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates");

/// Static assets served under `/static`, embedded from `src/static`.
pub static STATIC: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/static");

/// Every `.html` template in [`TEMPLATES`] as `(name, source)` pairs, named
/// relative to the template root (`base.html`, `fragments/entry.html`).
pub fn html_templates() -> impl Iterator<Item = (&'static str, &'static str)> {
    let mut templates = Vec::new();
    collect_html_templates(&TEMPLATES, &mut templates);
    templates.into_iter()
}

/// `Dir::files()` only walks the top level, so subdirectories are collected
/// manually.
fn collect_html_templates<'d>(directory: &'d Dir<'d>, templates: &mut Vec<(&'d str, &'d str)>) {
    for entry in directory.entries() {
        match entry {
            DirEntry::Dir(subdirectory) => collect_html_templates(subdirectory, templates),
            DirEntry::File(file) => {
                if file.path().extension().is_some_and(|ext| ext == "html")
                    && let (Some(name), Some(source)) = (file.path().to_str(), file.contents_utf8())
                {
                    templates.push((name, source));
                }
            }
        }
    }
}

/// Looks up an embedded static asset by its slash-separated path.
#[must_use]
pub fn static_file(path: &str) -> Option<&'static [u8]> {
    STATIC.get_file(path).map(File::contents)
}

/// Short content digest of an embedded static asset, used to version
/// `/static` URLs so browsers can cache them indefinitely.
#[must_use]
pub fn static_version(path: &str) -> Option<&'static str> {
    static VERSIONS: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
        let mut versions = HashMap::new();
        collect_versions(&STATIC, &mut versions);
        versions
    });
    VERSIONS.get(path).map(String::as_str)
}

/// `/static/<path>?v=<digest>` for an embedded asset; unknown paths are
/// served unversioned.
#[must_use]
pub fn static_url(path: &str) -> String {
    match static_version(path) {
        Some(version) => format!("/static/{path}?v={version}"),
        None => format!("/static/{path}"),
    }
}

/// Assets the service worker caches on install: the app shell and the
/// offline page, so a signed-in page that fails to load can fall back to it.
const PRECACHED: &[&str] = &[
    "app.css",
    "app.js",
    "theme-init.js",
    "vendor/htmx/htmx.min.js",
    "favicon.svg",
    "icons/icon-192.png",
];

/// Service worker source with its precache list filled in: the versioned
/// [`PRECACHED`] URLs plus `/offline`, and a cache version derived from
/// them, so every change to an asset installs a fresh worker. `precache`
/// false (filesystem assets in development) leaves the list empty, so
/// edited files are never served stale from the cache.
#[must_use]
pub fn service_worker(precache: bool) -> &'static str {
    fn build(precache: bool) -> String {
        let urls: Vec<String> = if precache {
            PRECACHED
                .iter()
                .map(|path| static_url(path))
                .chain(std::iter::once("/offline".to_owned()))
                .collect()
        } else {
            Vec::new()
        };
        let version = blake3::hash(urls.join("\n").as_bytes()).to_hex()[..12].to_owned();
        let config = serde_json::json!({ "version": version, "urls": urls });
        let source = STATIC
            .get_file("sw.js")
            .and_then(File::contents_utf8)
            .unwrap_or_default();
        source.replacen("self.__OXI_PRECACHE__", &config.to_string(), 1)
    }
    static WITH_CACHE: LazyLock<String> = LazyLock::new(|| build(true));
    static WITHOUT_CACHE: LazyLock<String> = LazyLock::new(|| build(false));
    if precache {
        &WITH_CACHE
    } else {
        &WITHOUT_CACHE
    }
}

/// Digests every embedded static file once, keyed by its path.
fn collect_versions(directory: &Dir<'_>, versions: &mut HashMap<String, String>) {
    for entry in directory.entries() {
        match entry {
            DirEntry::Dir(subdirectory) => collect_versions(subdirectory, versions),
            DirEntry::File(file) => {
                if let Some(path) = file.path().to_str() {
                    let digest = blake3::hash(file.contents()).to_hex()[..12].to_owned();
                    versions.insert(path.to_owned(), digest);
                }
            }
        }
    }
}

/// Brotli and gzip encodings of a compressible embedded asset.
pub struct Compressed {
    /// Brotli (quality 11).
    pub br: Vec<u8>,
    /// Gzip (best compression).
    pub gzip: Vec<u8>,
}

/// Precompressed encodings of an embedded text asset (CSS, JS, SVG, the
/// web app manifest),
/// computed once on first use instead of on every request. `None` for
/// binary or unknown files.
#[must_use]
pub fn compressed(path: &str) -> Option<&'static Compressed> {
    static COMPRESSED: LazyLock<HashMap<String, Compressed>> = LazyLock::new(|| {
        let mut files = Vec::new();
        collect_files(&STATIC, &mut files);
        files
            .into_iter()
            .filter(|(path, _)| {
                std::path::Path::new(path)
                    .extension()
                    .is_some_and(|extension| {
                        matches!(
                            extension.to_str(),
                            Some("css" | "js" | "svg" | "webmanifest")
                        )
                    })
            })
            .map(|(path, bytes)| (path, compress(bytes)))
            .collect()
    });
    COMPRESSED.get(path)
}

fn compress(bytes: &[u8]) -> Compressed {
    use std::io::Write as _;
    let mut br = Vec::new();
    {
        let mut writer = brotli::CompressorWriter::new(&mut br, 4096, 11, 22);
        // Writing into a Vec cannot fail.
        let _ = writer.write_all(bytes);
    }
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    let _ = gzip.write_all(bytes);
    Compressed {
        br,
        gzip: gzip.finish().unwrap_or_default(),
    }
}

/// Every embedded static file as `(path, bytes)`.
fn collect_files(directory: &'static Dir<'static>, files: &mut Vec<(String, &'static [u8])>) {
    for entry in directory.entries() {
        match entry {
            DirEntry::Dir(subdirectory) => collect_files(subdirectory, files),
            DirEntry::File(file) => {
                if let Some(path) = file.path().to_str() {
                    files.push((path.to_owned(), file.contents()));
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{html_templates, service_worker, static_file, static_url, static_version};

    #[test]
    fn templates_expose_relative_names() {
        let names: Vec<&str> = html_templates().map(|(name, _)| name).collect();
        assert!(names.contains(&"base.html"));
        assert!(names.iter().all(|name| !name.starts_with('/')));
    }

    #[test]
    fn static_lookup_serves_known_assets() {
        assert!(static_file("app.css").is_some());
        assert!(static_file("vendor/htmx/htmx.min.js").is_some());
        assert!(static_file("missing.css").is_none());
        assert_eq!(static_version("app.css").unwrap().len(), 12);
        assert!(static_file("manifest.webmanifest").is_some());
        assert!(static_file("icons/icon-512.png").is_some());
        assert!(static_file("icons/maskable-512.png").is_some());
        assert!(static_file("icons/apple-touch-icon.png").is_some());
    }

    #[test]
    fn static_urls_carry_the_content_digest() {
        let version = static_version("app.css").unwrap();
        assert_eq!(
            static_url("app.css"),
            format!("/static/app.css?v={version}")
        );
        assert_eq!(static_url("missing.css"), "/static/missing.css");
    }

    #[test]
    fn service_worker_lists_the_versioned_shell() {
        let cached = service_worker(true);
        assert!(!cached.contains("__OXI_PRECACHE__"));
        assert!(cached.contains(&static_url("app.css")));
        assert!(cached.contains("\"/offline\""));
        let uncached = service_worker(false);
        assert!(!uncached.contains(&static_url("app.css")));
        assert!(uncached.contains("\"urls\":[]"));
    }
}
