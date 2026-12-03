use std::collections::hash_map::DefaultHasher;
use std::ffi::OsString;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use thiserror::Error;

use crate::{CspMode, JsError, SourceFlavor, minify};

#[derive(Debug, Clone)]
struct Binding {
    input_path: PathBuf,
    output_path: PathBuf,
}

impl Binding {
    fn sidecar(&self, suffix: &str) -> PathBuf {
        let file_name = self
            .output_path
            .file_name()
            .map_or_else(|| OsString::from("bundle.js"), OsString::from);
        let mut hash_name = file_name;
        hash_name.push(suffix);
        self.output_path.with_file_name(hash_name)
    }
}

/// Controls how a lazy bundle should be post-processed after `bun` emits JS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LazyBundleMinifyLevel {
    /// Only bundle/transpile the input with `bun`; do not run the Rust minifier.
    None,
    /// Bundle with `bun`, then minify the emitted JavaScript with `rs-js`.
    #[default]
    Syntax,
    /// Alias for the current Rust minify pipeline.
    ///
    /// `rs-js` does not currently expose a whitespace-only mode, so this maps to
    /// the same post-processing pass as `Syntax`.
    Whitespace,
    /// Bundle with `bun`, then obfuscate/minify the emitted JavaScript with `rs-js`.
    Identifiers,
}

impl LazyBundleMinifyLevel {
    fn post_process(
        self,
        output_path: &Path,
        source_text: &str,
        csp_mode: CspMode,
    ) -> Result<String, LazyBundleError> {
        let source_name = output_path.to_string_lossy();
        let builder = minify(source_name.as_ref(), source_text)
            .javascript()
            .csp_mode(csp_mode);

        let result = match self {
            Self::None => return Ok(source_text.to_owned()),
            Self::Whitespace | Self::Syntax => builder.run(),
            Self::Identifiers => builder.obfuscate().run(),
        };

        result
            .map(|processed| processed.code)
            .map_err(|source| LazyBundleError::Minify {
                output: output_path.to_path_buf(),
                source,
            })
    }
}

/// Error returned by the lazy bundling helper.
#[derive(Debug, Error)]
pub enum LazyBundleError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported lazy bundle input type: {}", .0.display())]
    UnsupportedSourceType(PathBuf),
    #[error("bun is required to bundle {}: {source}", input.display())]
    BunUnavailable {
        input: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("bun build failed for {} with status {status}", input.display())]
    BunFailed { input: PathBuf, status: ExitStatus },
    #[error("rs-js post-processing failed for {}: {source}", output.display())]
    Minify {
        output: PathBuf,
        #[source]
        source: JsError,
    },
}

/// Builder for lazily bundling TypeScript/JavaScript assets into JavaScript.
///
/// This helper is intentionally small:
/// - `bun` handles module bundling / TS transpilation
/// - `rs-js` optionally minifies the emitted JavaScript
/// - a content hash prevents unnecessary rebuilds
#[derive(Debug)]
pub struct LazyBundleBuilder {
    bindings: Vec<Binding>,
    minify_level: LazyBundleMinifyLevel,
    watching: Vec<PathBuf>,
    csp_mode: CspMode,
}

impl Default for LazyBundleBuilder {
    fn default() -> Self {
        Self {
            bindings: Vec::new(),
            minify_level: LazyBundleMinifyLevel::default(),
            watching: Vec::new(),
            csp_mode: CspMode::Off,
        }
    }
}

impl LazyBundleBuilder {
    /// Creates a new lazy bundle builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an input/output bundle binding.
    #[must_use]
    pub fn with_binding(
        mut self,
        input_path: impl AsRef<Path>,
        output_path: impl AsRef<Path>,
    ) -> Self {
        self.bindings.push(Binding {
            input_path: input_path.as_ref().to_path_buf(),
            output_path: output_path.as_ref().to_path_buf(),
        });
        self
    }

    /// Sets the post-processing level for emitted JavaScript.
    #[must_use]
    pub fn with_minify_level(mut self, minify_level: LazyBundleMinifyLevel) -> Self {
        self.minify_level = minify_level;
        self
    }

    /// Adds an extra path or directory to watch for hash invalidation.
    ///
    /// Existing tsconfig.json and jsconfig.json files above bundle sources are
    /// tracked automatically, including JSONC extends chains and conventional
    /// `node_modules` bases. Register custom resolution inputs explicitly.
    /// When adding a new config, rerun the build script once to discover it.
    #[must_use]
    pub fn with_watching(mut self, path: impl AsRef<Path>) -> Self {
        self.watching.push(path.as_ref().to_path_buf());
        self
    }

    /// Sets the CSP policy used by the optional `rs-js` post-processing step.
    #[must_use]
    pub fn with_csp_mode(mut self, csp_mode: CspMode) -> Self {
        self.csp_mode = csp_mode;
        self
    }

    /// Uses strict CSP validation during the optional `rs-js` post-processing step.
    #[must_use]
    pub fn strict_csp(self) -> Self {
        self.with_csp_mode(CspMode::Strict)
    }

    /// Uses compatible CSP validation during the optional `rs-js` post-processing step.
    #[must_use]
    pub fn compatible_csp(self) -> Self {
        self.with_csp_mode(CspMode::Compatible)
    }

    /// Disables CSP validation during the optional `rs-js` post-processing step.
    #[must_use]
    pub fn without_csp(self) -> Self {
        self.with_csp_mode(CspMode::Off)
    }

    /// Runs the configured lazy bundle pipeline.
    ///
    /// # Errors
    ///
    /// Returns an error if file I/O fails, `bun` is unavailable or fails, or
    /// the optional `rs-js` post-processing step rejects the emitted JavaScript.
    pub fn run(&self) -> Result<(), LazyBundleError> {
        let watched_files = self.collect_watched_files()?;
        let watched_hash = hash_files(&watched_files)?;

        watch_inputs(&watched_files);

        for binding in &self.bindings {
            validate_input_path(&binding.input_path)?;
            if let Some(parent) = binding.output_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut stamp = fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(binding.sidecar(".lazy-bundle.hash"))?;
            stamp.lock()?;
            let metafile = binding.sidecar(".lazy-bundle.meta.json");
            let cache_key = |inputs: &[PathBuf]| -> Result<String, LazyBundleError> {
                let mut hasher = DefaultHasher::new();
                (
                    env!("CARGO_PKG_VERSION"),
                    watched_hash,
                    &binding.input_path,
                    self.minify_level,
                    self.csp_mode,
                    hash_files(inputs)?,
                )
                    .hash(&mut hasher);
                Ok(format!("v3:{:016x}", hasher.finish()))
            };
            let mut stored = String::new();
            stamp.read_to_string(&mut stored)?;
            if stored.starts_with("v3:")
                && binding.output_path.is_file()
                && let Ok(inputs) = bundle_inputs(&metafile)
                && stored == cache_key(&inputs)?
            {
                watch_inputs(&inputs);
                continue;
            }

            // Bun writes the output before post-processing. A failed build must
            // leave the stamp invalid even if the caller restores the old settings.
            stamp.set_len(0)?;
            stamp.rewind()?;
            let build_started = std::time::SystemTime::now();
            bundle_with_bun(&binding.input_path, &binding.output_path, &metafile)?;
            let inputs = bundle_inputs(&metafile)?;
            watch_inputs(&inputs);

            let bundled = fs::read_to_string(&binding.output_path)?;
            let output =
                self.minify_level
                    .post_process(&binding.output_path, &bundled, self.csp_mode)?;
            fs::write(&binding.output_path, output)?;
            let key = cache_key(&inputs)?;
            // Bun may have read an earlier version of a file edited during this build.
            // Leave the stamp empty in that case so the next invocation rebuilds.
            if inputs.iter().all(|path| {
                fs::metadata(path)
                    .and_then(|m| m.modified())
                    .is_ok_and(|mtime| mtime < build_started)
            }) {
                stamp.write_all(key.as_bytes())?;
            }
        }

        Ok(())
    }

    fn collect_watched_files(&self) -> Result<Vec<PathBuf>, LazyBundleError> {
        let mut files = self
            .bindings
            .iter()
            .map(|binding| binding.input_path.clone())
            .collect::<Vec<_>>();

        for path in &self.watching {
            if path.is_dir() {
                for entry in fs::read_dir(path)? {
                    let path = entry?.path();
                    if is_watchable_source(&path) {
                        files.push(path);
                    }
                }
            } else {
                files.push(path.clone());
            }
        }

        files.sort();
        files.dedup();
        Ok(files)
    }
}

fn validate_input_path(input_path: &Path) -> Result<(), LazyBundleError> {
    if SourceFlavor::from_path(input_path).is_some() {
        Ok(())
    } else {
        Err(LazyBundleError::UnsupportedSourceType(
            input_path.to_path_buf(),
        ))
    }
}

fn is_watchable_source(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs")
    )
}

fn hash_files(files: &[PathBuf]) -> Result<u64, LazyBundleError> {
    let mut hash = DefaultHasher::new();

    for file in files {
        file.hash(&mut hash);
        let contents = match fs::read(file) {
            Ok(contents) => Some(contents),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        contents.hash(&mut hash);
    }

    Ok(hash.finish())
}

fn watch_inputs(inputs: &[PathBuf]) {
    for path in inputs {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn bundle_inputs(metafile: &Path) -> std::io::Result<Vec<PathBuf>> {
    let meta: serde_json::Value = serde_json::from_slice(&fs::read(metafile)?)?;
    let inputs = meta["inputs"].as_object().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Bun metafile has no inputs object",
        )
    })?;
    let mut paths = Vec::with_capacity(inputs.len());
    for input in inputs.keys() {
        // A data URL is embedded in its importer and has no file for Cargo to watch.
        if input.starts_with("dataurl:data:") {
            continue;
        }
        let mut path = Path::new(input);
        // Bun represents a path on another Windows drive as e.g. "../../D:/src/a.ts".
        if cfg!(windows) {
            let tail = Path::new(input.trim_start_matches("../"));
            if tail.is_absolute() {
                path = tail;
            }
        }
        paths.push(std::path::absolute(path)?);
    }
    let mut configs = std::collections::BTreeSet::new();
    for source in &paths {
        for dir in source.ancestors().skip(1) {
            for name in ["tsconfig.json", "jsconfig.json"] {
                collect_config(&dir.join(name), &mut configs)?;
            }
        }
    }
    paths.extend(configs);
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn config_value(path: &Path) -> std::io::Result<serde_json::Value> {
    let text = fs::read_to_string(path)?;
    // Bun owns syntax diagnostics. Even an unrecognized file stays in the key.
    Ok(jsonc_parser::parse_to_serde_value(
        text.trim_start_matches('\u{feff}'),
        &jsonc_parser::ParseOptions::default(),
    )
    .unwrap_or_default())
}

fn config_candidate(
    mut path: PathBuf,
    seen: &mut std::collections::BTreeSet<PathBuf>,
) -> std::io::Result<Option<PathBuf>> {
    if path.is_dir() {
        let package = path.join("package.json");
        if package.is_file() {
            seen.insert(package.canonicalize()?);
            if let Some(base) = config_value(&package)?["tsconfig"].as_str() {
                path.push(base);
            } else {
                path.push("tsconfig.json");
            }
        } else {
            path.push("tsconfig.json");
        }
    }
    if !path.is_file() {
        let mut name = path.into_os_string();
        name.push(".json");
        path = PathBuf::from(name);
    }
    Ok(path.is_file().then_some(path))
}

fn collect_config(
    path: &Path,
    seen: &mut std::collections::BTreeSet<PathBuf>,
) -> std::io::Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let mut pending = vec![path.to_path_buf()];
    while let Some(path) = pending.pop() {
        let path = path.canonicalize()?;
        if !seen.insert(path.clone()) {
            continue;
        }
        let config = config_value(&path)?;
        let extends = &config["extends"];
        let bases = extends
            .as_array()
            .map_or_else(|| std::slice::from_ref(extends), Vec::as_slice);
        for base in bases.iter().filter_map(serde_json::Value::as_str) {
            if base.starts_with('.') || Path::new(base).is_absolute() {
                if let Some(next) = config_candidate(path.with_file_name(base), seen)? {
                    pending.push(next);
                }
            } else {
                for dir in path.ancestors().skip(1) {
                    if let Some(next) = config_candidate(dir.join("node_modules").join(base), seen)?
                    {
                        pending.push(next);
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

fn bundle_with_bun(
    input_path: &Path,
    output_path: &Path,
    metafile: &Path,
) -> Result<(), LazyBundleError> {
    let mut metafile_arg = OsString::from("--metafile=");
    metafile_arg.push(metafile);
    let status = Command::new("bun")
        .arg("build")
        .arg(input_path)
        .arg("--outfile")
        .arg(output_path)
        .arg(metafile_arg)
        .status()
        .map_err(|source| LazyBundleError::BunUnavailable {
            input: input_path.to_path_buf(),
            source,
        })?;

    if status.success() {
        Ok(())
    } else {
        Err(LazyBundleError::BunFailed {
            input: input_path.to_path_buf(),
            status,
        })
    }
}
