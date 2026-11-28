use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

// All source directories consumed by the embedded build, including untracked
// source files. Exclude Cargo target/ and raw bench captures from both watches
// and Git status so building the project cannot dirty its own identity.
const INPUTS: &[&str] = &[
    ".cargo",
    "Cargo.lock",
    "Cargo.toml",
    "backplane",
    "bootloader",
    "carrier",
    "crates",
    "rust-toolchain.toml",
    "scripts",
    "tools",
    "version.txt",
    "xtask",
];

fn git(workspace: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(workspace)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn hash_bytes(hash: &str) -> [u8; 4] {
    assert!(
        matches!(hash.len(), 8 | 40 | 64) && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected an eight-digit Git prefix or a full Git object ID"
    );
    core::array::from_fn(|i| u8::from_str_radix(&hash[i * 2..i * 2 + 2], 16).unwrap())
}

fn source_build(workspace: &Path) -> Option<String> {
    git(workspace, &["ls-files", "--error-unmatch", "Cargo.toml"])?;
    // A worktree can have a detached HEAD, or its branch may live in the
    // common Git directory. Let Git resolve both locations.
    for name in [
        "HEAD".to_owned(),
        "index".to_owned(),
        "packed-refs".to_owned(),
    ]
    .into_iter()
    .chain(git(workspace, &["symbolic-ref", "-q", "HEAD"]))
    {
        let path = git(
            workspace,
            &["rev-parse", "--path-format=absolute", "--git-path", &name],
        )?;
        if Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let hash = hash_bytes(&git(workspace, &["rev-parse", "--verify", "HEAD"])?);
    let mut args = vec!["status", "--porcelain", "--untracked-files=normal", "--"];
    args.extend_from_slice(INPUTS);
    let dirty = !git(workspace, &args)?.is_empty();
    Some(format!(
        "Some(BuildStamp {{ commit: CommitHash({hash:?}), dirty: {dirty} }})"
    ))
}

fn main() {
    println!("cargo:rerun-if-env-changed=PDCAN_RELEASE_VERSION");
    println!("cargo:rerun-if-env-changed=PDCAN_HARDWARE_DESIGN_COMMIT");
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for path in INPUTS {
        println!("cargo:rerun-if-changed={}", workspace.join(path).display());
    }
    let value = match env::var("PDCAN_RELEASE_VERSION") {
        Ok(version) => {
            let parts: Vec<u16> = version
                .split('.')
                .map(|part| {
                    part.parse()
                        .expect("release version components must fit u16")
                })
                .collect();
            let [major, minor, patch] = parts[..] else {
                panic!("PDCAN_RELEASE_VERSION must be MAJOR.MINOR.PATCH");
            };
            assert_eq!(
                version,
                format!("{major}.{minor}.{patch}"),
                "invalid release version"
            );
            format!("Some(FirmwareVersion {{ major: {major}, minor: {minor}, patch: {patch} }})")
        }
        Err(env::VarError::NotPresent) => "None".to_owned(),
        Err(error) => panic!("invalid PDCAN_RELEASE_VERSION: {error}"),
    };
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    let source = source_build(&workspace).unwrap_or_else(|| "None".into());
    let hardware = match env::var("PDCAN_HARDWARE_DESIGN_COMMIT") {
        Ok(v) => format!("Some(CommitHash({:?}))", hash_bytes(&v)),
        Err(env::VarError::NotPresent) => "None".into(),
        Err(error) => panic!("invalid PDCAN_HARDWARE_DESIGN_COMMIT: {error}"),
    };
    fs::write(output.join("source_build.rs"), format!(
        "pub const SOURCE_BUILD: Option<BuildStamp> = {source};\npub const HARDWARE_DESIGN: Option<CommitHash> = {hardware};\n"
    )).expect("write source identities");
    fs::write(output.join("release_version.rs"), format!("{value}\n"))
        .expect("write release version");
}
