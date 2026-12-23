use std::{fs, path::Path};

/// rust-embed needs `ui/dist` to exist. Building the server without the UI is
/// useful while developing, so fall back to a page that says what to do.
fn main() {
    println!("cargo:rerun-if-changed=ui/dist");
    let dist = Path::new("ui/dist");
    if !dist.join("index.html").exists() {
        println!("cargo:warning=ui/dist is missing; embedding a placeholder dashboard. Run `npm ci && npm run build` in ui/ first.");
        fs::create_dir_all(dist).expect("create ui/dist");
        fs::write(
            dist.join("index.html"),
            "<!doctype html><title>AgentPlan</title><p>Dashboard not built. Run <code>npm ci && npm run build</code> in <code>ui/</code>, then rebuild.",
        )
        .expect("write placeholder");
    }
}
