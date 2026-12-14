//! mise.toml's toolchain pins are the ones CI and releases build with.

fn read(path: &str) -> String {
    std::fs::read_to_string(format!("{}/../../{path}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// What follows each `prefix` that starts a trimmed line, up to a closing quote or brace.
fn values<'a>(text: &'a str, prefix: &'a str) -> impl Iterator<Item = &'a str> {
    text.lines().filter_map(move |line| line.trim().strip_prefix(prefix)?.split(['"', ' ', '}']).next())
}

#[test]
fn ci_and_releases_build_with_the_toolchains_mise_toml_pins() {
    let pins = read("mise.toml");
    let rust = values(&pins, "rust = { version = \"").next().unwrap();
    let zig = values(&pins, "zig = \"").next().unwrap();
    let targets = pins.split_once("targets = \"").unwrap().1.split_once('"').unwrap().0;
    let (ci, release) = (read(".github/workflows/ci.yml"), read(".github/workflows/release.yml"));
    for workflow in [&ci, &release] {
        assert_eq!(values(workflow, "RUST_TOOLCHAIN: ").collect::<Vec<_>>(), [rust]);
        let zigs: Vec<_> = values(workflow, "version: ").collect();
        assert_eq!(zigs, vec![zig; workflow.matches("mlugg/setup-zig@").count()], "one Zig version per setup-zig step");
    }
    let released: Vec<_> = release
        .split("target: ")
        .filter_map(|rest| rest.split([',', ' ']).next().filter(|t| t.ends_with("-linux-musl")))
        .collect();
    assert!(!released.is_empty());
    for target in released {
        assert!(targets.split(',').any(|t| t == target), "mise.toml lacks {target}");
    }
}
