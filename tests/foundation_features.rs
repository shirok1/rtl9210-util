use std::process::Command;

#[test]
fn foundation_uses_only_selected_bindings() {
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "tree",
            "--offline",
            "--locked",
            "-e",
            "normal",
            "-i",
            "objc2-foundation",
            "--depth",
            "0",
            "--format",
            "{f}",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let features = String::from_utf8(output.stdout).unwrap();
    let enabled: Vec<_> = features.trim().split(',').collect();
    assert!(!enabled.contains(&"default"), "{features}");
    for required in ["NSData", "NSError", "NSString"] {
        assert!(
            enabled.contains(&required),
            "missing {required} in {features}"
        );
    }
}
