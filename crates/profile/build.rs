//! Converts the built-in profiles (`../../profiles/**/*.yaml`, not the
//! `*.test.yaml` files) to one JSON array `[{"file", "doc"}]` in OUT_DIR, so
//! the program embeds them without carrying a YAML parser.

#[allow(dead_code)]
#[path = "src/yaml_json.rs"]
mod yaml_json;

use std::path::{Path, PathBuf};

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.expect("read_dir entry").path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect(&p, out);
        } else {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with(".yaml") && !name.ends_with(".test.yaml") {
                out.push(p);
            }
        }
    }
}

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root = manifest.join("../../profiles");
    println!("cargo::rerun-if-changed={}", root.display());

    let mut files = Vec::new();
    collect(&root, &mut files);
    let mut docs = Vec::new();
    for path in files {
        let rel = path.strip_prefix(&root).expect("under profiles/");
        let rel = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let doc = yaml_json::yaml_to_json(&text).unwrap_or_else(|e| panic!("profiles/{rel}: {e}"));
        docs.push(serde_json::json!({"file": rel, "doc": doc}));
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("profiles.json");
    let json = serde_json::to_string(&docs).expect("profiles to JSON");
    std::fs::write(&out, json).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
}
