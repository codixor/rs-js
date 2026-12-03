use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use rs_js::{
    CspMode,
    lazy_bundle::{LazyBundleBuilder, LazyBundleError, LazyBundleMinifyLevel},
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            Self(std::env::temp_dir().join(format!("rs-js-lazy-{}-{unique}", std::process::id())));
        fs::create_dir(&dir.0).unwrap();
        dir
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "requires Bun on PATH"]
fn cache_tracks_settings_missing_output_and_failed_rebuilds() {
    let dir = TempDir::new();
    let input = dir.0.join("entry.ts");
    let output = dir.0.join("bundle.js");
    fs::write(
        &input,
        "export function twice(num: number) { return num * 2; }",
    )
    .unwrap();
    let bundle = |level, csp| {
        LazyBundleBuilder::new()
            .with_binding(&input, &output)
            .with_minify_level(level)
            .with_csp_mode(csp)
            .run()
    };

    bundle(LazyBundleMinifyLevel::None, CspMode::Off).unwrap();
    let original = fs::read_to_string(&output).unwrap();
    bundle(LazyBundleMinifyLevel::Syntax, CspMode::Off).unwrap();
    let minified = fs::read_to_string(&output).unwrap();
    assert_ne!(original, minified);
    fs::remove_file(&output).unwrap();
    bundle(LazyBundleMinifyLevel::Syntax, CspMode::Off).unwrap();
    assert_eq!(fs::read_to_string(&output).unwrap(), minified);

    fs::write(&input, "setTimeout('sample', 5);").unwrap();
    bundle(LazyBundleMinifyLevel::Syntax, CspMode::Off).unwrap();
    let prior = fs::read_to_string(&output).unwrap();
    assert!(matches!(
        bundle(LazyBundleMinifyLevel::Syntax, CspMode::Strict),
        Err(LazyBundleError::Minify { .. })
    ));
    bundle(LazyBundleMinifyLevel::Syntax, CspMode::Off).unwrap();
    assert_eq!(fs::read_to_string(&output).unwrap(), prior);
}

#[test]
#[ignore = "requires Bun on PATH"]
fn nested_imports_invalidate_the_bundle_without_explicit_watch_paths() {
    let dir = TempDir::new();
    let nested = dir.0.join("shared/nested");
    fs::create_dir_all(&nested).unwrap();
    let input = dir.0.join("main.ts");
    let output = dir.0.join("bundle.js");
    let middle = dir.0.join("shared/index.ts");
    let leaf = nested.join("value.json");
    fs::write(
        &input,
        "import {answer} from './shared'; import n from 'data:text/javascript,export default 42'; console.log(n, answer)",
    )
    .unwrap();
    fs::write(
        &middle,
        "export {default as answer} from './nested/value.json'",
    )
    .unwrap();
    fs::write(&leaf, r#""before_change""#).unwrap();
    let builder = LazyBundleBuilder::new().with_binding(&input, &output);
    builder.run().unwrap();
    let out_file = fs::File::options().write(true).open(&output).unwrap();
    out_file
        .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
        .unwrap();
    let cached_time = out_file.metadata().unwrap().modified().unwrap();
    drop(out_file);
    builder.run().unwrap();
    assert_eq!(
        fs::metadata(&output).unwrap().modified().unwrap(),
        cached_time
    );
    assert!(
        fs::read_to_string(&output)
            .unwrap()
            .contains("before_change")
    );
    fs::write(&leaf, r#""after_change""#).unwrap();
    builder.run().unwrap();
    assert!(
        fs::read_to_string(&output)
            .unwrap()
            .contains("after_change")
    );
    fs::remove_file(&leaf).unwrap();
    assert!(builder.run().is_err());
    fs::write(&middle, "export const answer = 'replacement'").unwrap();
    builder.run().unwrap();
    assert!(fs::read_to_string(output).unwrap().contains("replacement"));
}

#[test]
#[ignore = "requires Bun on PATH"]
fn config_only_alias_changes_invalidate_cached_output() {
    let dir = TempDir::new();
    let input = dir.0.join("main.ts");
    let output = dir.0.join("bundle.js");
    fs::write(&input, "import value from '@choice'; console.log(value)").unwrap();
    fs::write(dir.0.join("a.ts"), "export default 'alpha'").unwrap();
    fs::write(dir.0.join("b.ts"), "export default 'bravo'").unwrap();
    let builder = LazyBundleBuilder::new().with_binding(&input, &output);
    for (name, expected) in [("a", "alpha"), ("b", "bravo")] {
        let config = serde_json::json!({"compilerOptions":{"baseUrl":".","paths":{"@choice":[format!("./{name}.ts")]}}});
        fs::write(dir.0.join("tsconfig.json"), config.to_string()).unwrap();
        builder.run().unwrap();
        assert!(fs::read_to_string(&output).unwrap().contains(expected));
    }
}

#[test]
#[ignore = "requires Bun on PATH"]
fn inherited_jsonc_changes_invalidate_cached_output() {
    let dir = TempDir::new();
    let input = dir.0.join("main.ts");
    let output = dir.0.join("bundle.js");
    fs::write(&input, "import value from '@choice'; console.log(value)").unwrap();
    fs::write(dir.0.join("a.ts"), "export default 'alpha'").unwrap();
    fs::write(dir.0.join("b.ts"), "export default 'bravo'").unwrap();
    fs::write(
        dir.0.join("tsconfig.json"),
        "{ // project\n \"extends\": \"./base.json\", }",
    )
    .unwrap();
    let builder = LazyBundleBuilder::new().with_binding(&input, &output);
    for (name, expected) in [("a", "alpha"), ("b", "bravo")] {
        let config = serde_json::json!({"compilerOptions":{"baseUrl":".","paths":{"@choice":[format!("./{name}.ts")]}}});
        fs::write(dir.0.join("base.json"), config.to_string()).unwrap();
        builder.run().unwrap();
        assert!(fs::read_to_string(&output).unwrap().contains(expected));
    }
}
