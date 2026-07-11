//! Use the Git commit for a loose Cargo binary when release tooling did not stamp it.

use std::path::Path;
use std::process::Command;

pub fn stamp_loose_binary() {
    println!("cargo:rerun-if-env-changed=STABLE_GIT_COMMIT");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../build-info/stamp.rs");
    if std::env::var_os("STABLE_GIT_COMMIT").is_some() {
        return;
    }

    if let Some(commit) = git_output(&["rev-parse", "--verify", "HEAD"]) {
        println!("cargo:rustc-env=CODEX_FORK_GIT_COMMIT={commit}");
    }
    track_git_path("HEAD");
    track_git_path("packed-refs");
    if let Some(head_ref) = git_output(&["symbolic-ref", "-q", "HEAD"]) {
        track_git_path(&head_ref);
    }
}

fn git_output(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?;
    Some(value.trim().to_string())
}

fn track_git_path(path: &str) {
    if let Some(git_path) = git_output(&["rev-parse", "--git-path", path])
        && Path::new(&git_path).is_file()
    {
        println!("cargo:rerun-if-changed={git_path}");
    }
}
