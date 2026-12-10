use std::process::Command;

fn enabled_features(package: &str) -> Vec<String> {
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "tree",
            "--offline",
            "--locked",
            "-e",
            "normal",
            "-i",
            package,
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
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .split(',')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn foundation_uses_only_selected_bindings() {
    let enabled = enabled_features("objc2-foundation");
    assert!(!enabled.iter().any(|f| f == "default"), "{enabled:?}");
    for required in ["NSData", "NSError", "NSString"] {
        assert!(
            enabled.iter().any(|f| f == required),
            "missing {required} in {enabled:?}"
        );
    }
    assert!(!enabled.iter().any(|f| f == "NSUUID"), "{enabled:?}");
}

#[test]
fn governed_crates_avoid_unused_default_features() {
    let usb_host = enabled_features("objc2-io-usb-host");
    assert!(!usb_host.iter().any(|f| f == "default"), "{usb_host:?}");
    assert!(
        !usb_host
            .iter()
            .any(|f| f.starts_with("IOUSBHostCI") || f == "IOUSBHostStream"),
        "{usb_host:?}"
    );

    let dispatch = enabled_features("dispatch2");
    assert!(!dispatch.iter().any(|f| f == "default"), "{dispatch:?}");
    assert!(!dispatch.iter().any(|f| f == "block2"), "{dispatch:?}");

    let signal = enabled_features("signal-hook");
    assert!(signal.is_empty(), "{signal:?}");
}
