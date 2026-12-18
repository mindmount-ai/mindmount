// The build script of the two binaries (mindmount-cli and mindmount-server include it). It sets
// `MINDMOUNT_BUILD_VERSION` and `MINDMOUNT_BUILD_COMMIT`, which `--version` prints.
//
// The version in Cargo.toml is a placeholder (`0.0.0`), so the version comes from, in order:
// 1. `MINDMOUNT_VERSION`, set by the release workflow (and the Dockerfile's build argument);
// 2. `git describe --tags`: `0.2.0` on a tag, `0.2.0-12-gabc1234` twelve commits after it;
// 3. the file `.git-archive-version`, which `git archive` stamps (export-subst in
//    .gitattributes), so GitHub's source archives of a tag know it;
// 4. otherwise `0.0.0-dev`.
// The commit comes from `MINDMOUNT_COMMIT`, then git, then the stamped file, else `unknown`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=MINDMOUNT_VERSION");
    println!("cargo:rerun-if-env-changed=MINDMOUNT_COMMIT");
    let root =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo")).join("../..");
    let archive = root.join(".git-archive-version");
    println!("cargo:rerun-if-changed={}", archive.display());
    watch_git(&root);
    let stamped = stamped(&archive);

    let version = env("MINDMOUNT_VERSION")
        .or_else(|| git(&root, &["describe", "--tags", "--match", "v[0-9]*"]))
        .or_else(|| stamped.as_ref().and_then(|s| s.0.clone()))
        .map(|v| v.strip_prefix('v').map(str::to_owned).unwrap_or(v))
        .unwrap_or_else(|| "0.0.0-dev".to_owned());
    let commit = env("MINDMOUNT_COMMIT")
        .or_else(|| git(&root, &["rev-parse", "--short=12", "HEAD"]))
        .or_else(|| stamped.and_then(|s| s.1))
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=MINDMOUNT_BUILD_VERSION={version}");
    println!("cargo:rustc-env=MINDMOUNT_BUILD_COMMIT={commit}");
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// The tag description and commit from a stamped `.git-archive-version`; `None` for a field
/// that `git archive` did not fill in (a checkout holds the `$Format:...$` text).
fn stamped(path: &Path) -> Option<(Option<String>, Option<String>)> {
    let text = std::fs::read_to_string(path).ok()?;
    let field = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
            .filter(|v| !v.is_empty() && !v.contains("$Format"))
            .map(str::to_owned)
    };
    let commit = field("commit:").map(|c| c.chars().take(12).collect());
    Some((field("describe:"), commit))
}

/// Rebuild when HEAD moves or tags change, watching only files that exist: cargo reruns a
/// build script on every build when a watched path is missing.
fn watch_git(root: &Path) {
    let paths = ["HEAD", "packed-refs", "refs/tags"]
        .into_iter()
        .map(str::to_owned)
        .chain(git(root, &["symbolic-ref", "-q", "HEAD"]));
    for path in paths {
        if let Some(file) = git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-path", &path],
        ) && Path::new(&file).exists()
        {
            println!("cargo:rerun-if-changed={file}");
        }
    }
}
