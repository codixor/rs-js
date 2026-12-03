use rs_js::minify;

mod support;

use support::assert_golden;

#[test]
fn host_can_call_embedded_bindings_after_minification_and_mangling() {
    let source = "export default function boot(input) { return input + 1; }
                  export class Reader { read() { return 2; } }
                  export const offset = 39;";
    for builder in [
        minify("host.mjs", source).embeddable(),
        minify("host.mjs", source).embeddable().obfuscate(),
    ] {
        let code = builder.code().unwrap();
        for binding in ["boot", "Reader", "offset"] {
            assert!(code.contains(binding), "{binding} missing from {code}");
        }
        check_host(&code, "boot(new Reader().read() + offset) === 42");
    }
}

fn check_host(code: &str, assertion: &str) {
    use std::{io::ErrorKind, process::Command};
    let result = Command::new("node")
        .arg("-e")
        .arg(
            r"
            const vm = require('node:vm');
            const host = vm.createContext({});
            vm.runInContext(process.argv[1], host);
            if (!vm.runInContext(process.argv[2], host)) process.exit(1);
        ",
        )
        .arg(code)
        .arg(assertion)
        .output();
    match result {
        Ok(result) => assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        ),
        Err(err) if err.kind() == ErrorKind::NotFound => (),
        Err(err) => panic!("could not run Node: {err}"),
    }
}

#[test]
fn local_export_aliases_are_live_host_bindings() {
    let source = r#"export { inner as boot, value as current, value as "current-value", value };
                    const boot = 40;
                    let value = 1;
                    function inner() { return boot + ++value; }"#;
    for code in [
        rs_js::normalize_embeddable("widget.mjs", source).unwrap(),
        minify("widget.mjs", source).embeddable().code().unwrap(),
        minify("widget.mjs", source)
            .embeddable()
            .obfuscate()
            .code()
            .unwrap(),
    ] {
        assert!(code.contains("current-value"), "{code}");
        check_host(
            &code,
            "current === 1 && boot() === 42 && current === 2 && this['current-value'] === value",
        );
    }
}

#[test]
fn minify_embeddable_matches_the_production_golden() {
    let source = r#"
export default function boot() {
  const label = "hello";
  return { label, value: 42 };
}
window.runtime = boot();
"#;
    let output = minify("runtime.mjs", source)
        .module()
        .embeddable()
        .run()
        .expect("embeddable minify works");
    let surface = format!(
        "flavor={}\nmangled={}\ninput_bytes={}\noutput_bytes={}\ncode={}\n",
        output.source_flavor.as_str(),
        output.mangling_applied,
        output.input_bytes,
        output.output_bytes,
        output.code,
    );
    assert_golden("embeddable_minify_surface.txt", &surface);
}

#[test]
fn obfuscate_source_matches_the_production_golden() {
    let source = r#"
function boot(answer) {
  const message = "hello";
  return { message, answer };
}
window.runtime = boot(42);
"#;
    let output = minify("runtime.js", source)
        .javascript()
        .compatible_csp()
        .obfuscate()
        .run()
        .expect("obfuscate should succeed");
    let surface = format!(
        "flavor={}\nmangled={}\noutput_bytes={}\ncode={}\n",
        output.source_flavor.as_str(),
        output.mangling_applied,
        output.output_bytes,
        output.code,
    );
    assert_golden("obfuscate_surface.txt", &surface);
}

#[test]
fn obfuscate_source_skips_mangling_for_indirect_eval_patterns() {
    let source = "globalThis.eval('40 + 2'); const value = 42; window.answer = value;";
    let output = minify("runtime.js", source)
        .javascript()
        .compatible_csp()
        .obfuscate()
        .run()
        .expect("compatible obfuscation should still work");

    assert!(!output.mangling_applied);
    assert!(output.report.indirect_eval_calls >= 1);
}

#[test]
fn module_receivers_survive_embedding() {
    let source = "export function receiver(){return (()=>this)()} export class Boxed { value=this; static { this.ready=true } }";
    for code in [
        rs_js::normalize_embeddable("widget.mjs", source).unwrap(),
        minify("widget.mjs", source).embeddable().code().unwrap(),
    ] {
        check_host(
            &code,
            "receiver() === undefined && receiver.call(7) === 7 && Boxed.ready && new Boxed().value instanceof Boxed",
        );
    }
    for source in [
        "export const x = this",
        "export const f = () => this",
        "export class C { [this.key] = 1 }",
    ] {
        assert!(rs_js::normalize_embeddable("widget.mjs", source).is_err());
    }
    let classic =
        rs_js::normalize_embeddable("widget.cjs", "function receiver(){return this}").unwrap();
    check_host(&classic, "receiver() === this");
    let hashbang = rs_js::normalize_embeddable(
        "widget.mjs",
        "#!/usr/bin/env node\nexport function f(){return this}",
    )
    .unwrap();
    assert!(hashbang.starts_with("#!"));
    check_host(&hashbang, "f() === undefined");
}

#[test]
fn only_type_wildcard_reexports_are_erased() {
    let script = rs_js::normalize_embeddable(
        "widget.ts",
        "export type * from './types'; export const n = 7;",
    )
    .unwrap();
    assert!(!script.contains("./types"));
    check_host(&script, "n === 7");
    assert!(rs_js::normalize_embeddable("widget.ts", "export * from './values';").is_err());
}
