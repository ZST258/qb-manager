use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=QB_MANAGER_GIT_COMMIT");
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/refs/heads");

    let commit = std::env::var("QB_MANAGER_GIT_COMMIT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            Command::new("git")
                .args(["rev-parse", "--short=12", "HEAD"])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .map(|value| value.trim().to_string())
        })
        .unwrap_or_else(|| "unknown".to_string());
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "unknown".to_string());
    println!("cargo:rustc-env=QB_MANAGER_GIT_COMMIT={commit}");
    println!("cargo:rustc-env=QB_MANAGER_BUILD_TARGET={target}");
    println!("cargo:rustc-env=QB_MANAGER_BUILD_PROFILE={profile}");
}
