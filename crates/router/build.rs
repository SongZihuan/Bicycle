//! Embeds the checked-out git commit in `--version` output.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

fn main() {
    let hash = git(&["rev-parse", "--short=7", "HEAD"])
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=BICYCLE_GIT_HASH={hash}");

    // Re-run when the checked-out commit changes: HEAD itself for branch
    // switches, the branch ref for new commits (and packed-refs for packed refs).
    if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        let dir = dir.trim();
        println!("cargo:rerun-if-changed={dir}/HEAD");
        println!("cargo:rerun-if-changed={dir}/packed-refs");
        if let Some(head_ref) = git(&["symbolic-ref", "-q", "HEAD"]) {
            println!("cargo:rerun-if-changed={dir}/{}", head_ref.trim());
        }
    }
}
