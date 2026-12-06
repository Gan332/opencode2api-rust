fn main() {
    println!("cargo:rerun-if-env-changed=OPENCODE2API_VERSION");
    println!("cargo:rerun-if-env-changed=GITHUB_REF_NAME");
    let tag = std::env::var("GITHUB_REF_NAME")
        .ok()
        .filter(|value| value.starts_with('v'));
    let version = std::env::var("OPENCODE2API_VERSION")
        .ok()
        .or(tag)
        .or_else(|| std::env::var("CARGO_PKG_VERSION").ok())
        .unwrap_or_else(|| "dev".to_string());
    println!("cargo:rustc-env=OPENCODE2API_VERSION={version}");
}
