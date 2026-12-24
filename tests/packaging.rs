use serde_json::Value;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn read(path: &str) -> String {
    // Normalize CRLF so the tests behave the same on Windows checkouts.
    fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read {path}: {e}"))
        .replace("\r\n", "\n")
}

#[test]
fn version_and_skill_sync() {
    let cargo = read("Cargo.toml");
    assert!(cargo.contains("version = \"2.0.0\""), "Cargo version");
    let plugin: Value = serde_json::from_str(&read(".claude-plugin/plugin.json")).unwrap();
    assert_eq!(plugin["version"], "2.0.0");
    assert!(plugin["skills"].as_str().unwrap().contains("skills"));
    let market: Value = serde_json::from_str(&read(".claude-plugin/marketplace.json")).unwrap();
    assert_eq!(market["plugins"][0]["version"], "2.0.0");
    let runlib = read("src/lib.rs");
    assert!(runlib.contains("CLAUDE3D") || runlib.contains("pub mod actions"), "lib modules");

    let root_skill = read("SKILL.md");
    let copy_skill = read("skills/claude-3d-builds/SKILL.md");
    assert_eq!(root_skill, copy_skill, "SKILL.md copies must match");
    assert!(root_skill.starts_with("---\n"));
    assert!(root_skill.contains("name: claude-3d-builds"));
    for phrase in [
        "Design it",
        "Try it",
        "Build it",
        "claude3d build",
        "claude3d stress",
        "claude3d export",
        "model.rhai",
    ] {
        assert!(root_skill.contains(phrase), "SKILL missing {phrase:?}");
    }
}

#[test]
fn launcher_and_docs() {
    let mcp = read(".mcp.json");
    assert!(mcp.contains("CLAUDE_PLUGIN_ROOT"));
    assert!(mcp.contains("bin/claude3d-mcp"));
    let bin = read("bin/claude3d-mcp");
    assert!(bin.starts_with("#!/bin/sh"));
    assert!(bin.contains("mcp"));
    assert!(bin.contains("target/release/claude3d"));
    #[cfg(unix)]
    assert!(fs::metadata("bin/claude3d-mcp").unwrap().permissions().mode() & 0o111 != 0);
    let demo = read("scripts/demo.sh");
    assert!(demo.contains("claude3d"));
    #[cfg(unix)]
    assert!(fs::metadata("scripts/demo.sh").unwrap().permissions().mode() & 0o111 != 0);

    let readme = read("README.md");
    for phrase in [
        "docs/REVERSE-ENGINEERING.md",
        "scripts/demo.sh",
        "examples/hook",
        "examples/stand",
        "examples/laser-organizer",
        "skills/claude-3d-builds",
        "Not affiliated with",
        "model.rhai",
        "cargo build --release",
    ] {
        assert!(readme.contains(phrase), "README missing {phrase:?}");
    }

    let docs = read("docs/REVERSE-ENGINEERING.md");
    for phrase in [
        "Public sources",
        "What the public record describes",
        "Fidelity matrix",
        "Unknowns",
        "not affiliated",
        "build123d",
    ] {
        assert!(docs.to_lowercase().contains(&phrase.to_lowercase()), "docs missing {phrase:?}");
    }

    let lic = read("LICENSE");
    assert!(lic.contains("MIT License"));
    assert!(lic.to_lowercase().contains("not affiliated"));
}

#[test]
fn examples_and_no_python_left() {
    for ex in ["hook", "stand", "laser-organizer"] {
        let dir = format!("examples/{ex}");
        assert!(fs::metadata(format!("{dir}/model.rhai")).unwrap().is_file());
        assert!(!fs::metadata(format!("{dir}/model.py")).is_ok(), "{dir} still has model.py");
        let model = read(&format!("{dir}/model.rhai"));
        assert!(model.contains("fn build(p)"));
        assert!(model.contains("let params"));
    }
    let mut stack = vec![std::path::PathBuf::from("src")];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().and_then(|s| s.to_str()) == Some("py") {
                panic!("leftover Python file: {}", p.display());
            }
        }
    }
    assert!(!std::path::Path::new("pyproject.toml").exists());
}
