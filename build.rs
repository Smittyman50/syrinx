//! Finds out which version this is, for `syrinx::VERSION`.

use std::path::Path;
use std::process::Command;

/// What the program is made of. Other files, such as the README, don't make it another version.
const SOURCES: [&str; 4] = ["src", "Cargo.toml", "Cargo.lock", "build.rs"];

fn main() {
    let mut version = env!("CARGO_PKG_VERSION").to_owned();
    for path in SOURCES {
        println!("cargo::rerun-if-changed={path}");
    }
    // Not in a copy without its history, or one that lies inside another repository.
    if Path::new(".git").exists() {
        // A new commit or tag changes one of these. Cargo would always build again for one that isn't there.
        for name in ["HEAD", "logs/HEAD", "refs/tags", "packed-refs"] {
            if let Some(path) = git(&["rev-parse", "--git-path", name]).filter(|path| Path::new(path).exists()) {
                println!("cargo::rerun-if-changed={path}");
            }
        }
        if let Some(commit) = git(&["rev-parse", "--short=7", "HEAD"]) {
            let release = format!("v{version}");
            let tagged = git(&["tag", "--points-at", "HEAD"]).is_some_and(|tags| tags.lines().any(|t| t == release));
            let mut status = vec!["status", "--porcelain", "--"];
            status.extend(SOURCES);
            let changed = git(&status).is_none_or(|files| !files.is_empty());
            if !tagged || changed {
                version += &format!("+{commit}");
            }
            if changed {
                version += ".changed";
            }
        }
    }
    println!("cargo::rustc-env=SYRINX_VERSION={version}");
}

fn git(arguments: &[&str]) -> Option<String> {
    let output = Command::new("git").env("GIT_OPTIONAL_LOCKS", "0").args(arguments).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
