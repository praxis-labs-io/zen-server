#[path = "../../patch.rs"]
mod patch;

#[test]
fn our_ghostty_patch_applies_once_and_keeps_the_other_changes_of_the_tree() {
    let file = "src/terminal/kitty/graphics_exec.zig";
    let vendored = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/ghostty").join(file);
    let tree = std::path::Path::new(env!("OUT_DIR")).join("patch-test");
    let copied = tree.join(file);
    std::fs::create_dir_all(copied.parent().unwrap()).unwrap();
    let source = std::fs::read_to_string(vendored).unwrap() + "// another patch\n";
    std::fs::write(&copied, source).unwrap();

    let ours = include_str!("../../kitty-upload.patch");
    patch::apply(&tree, ours);
    let once = std::fs::read_to_string(&copied).unwrap();
    assert_eq!(once.matches("fn checkLoadLimit(").count(), 1);
    assert!(once.ends_with("// another patch\n"));
    patch::apply(&tree, ours);
    assert_eq!(std::fs::read_to_string(&copied).unwrap(), once);
    std::fs::remove_dir_all(tree).unwrap();
}

#[test]
fn a_patch_applies_to_a_tree_whose_path_is_spelled_in_another_case() {
    let folder = std::path::Path::new(env!("OUT_DIR")).join("Patch-Case");
    let file = folder.join("tree/file");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "old\n").unwrap();
    let respelled = folder.with_file_name("patch-case").join("tree");
    if respelled.exists() {
        let patch = "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\n";
        patch::apply(&respelled, patch);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new\n");
    }
    std::fs::remove_dir_all(folder).unwrap();
}
