use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(command: &mut Command) -> Output {
    let output = command.output().expect("start release test command");
    assert!(
        output.status.success(),
        "release test command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

struct SigningFixture {
    directory: tempfile::TempDir,
    private_key: String,
}

impl SigningFixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("release test directory");
        run(Command::new("sha256sum").arg("--version"));
        run(Command::new("openssl").current_dir(directory.path()).args([
            "genpkey",
            "-algorithm",
            "ED25519",
            "-out",
            "private.pem",
        ]));
        run(Command::new("openssl").current_dir(directory.path()).args([
            "pkey",
            "-in",
            "private.pem",
            "-pubout",
            "-out",
            "public.pem",
        ]));
        let private_key = fs::read_to_string(directory.path().join("private.pem"))
            .expect("read throwaway signing key");
        Self {
            directory,
            private_key,
        }
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    fn signer(&self) -> Command {
        let script =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/release/sign_release.sh");
        let mut signer = Command::new("bash");
        signer.arg(script).current_dir(self.path());
        signer.env("GOBBY_RELEASE_SIGNING_KEY", &self.private_key);
        signer
    }

    fn verify(&self, path: &str) {
        run(Command::new("openssl").current_dir(self.path()).args([
            "pkeyutl",
            "-verify",
            "-pubin",
            "-inkey",
            "public.pem",
            "-rawin",
            "-in",
            path,
            "-sigfile",
            &format!("{path}.sig"),
        ]));
    }
}

#[test]
fn sums_signature_verifies() {
    let fixture = SigningFixture::new();
    fs::write(fixture.path().join("z-last"), b"last").unwrap();
    fs::write(fixture.path().join("a-first"), b"first").unwrap();

    run(fixture.signer().args(["sums", "z-last", "a-first"]));

    let expected = run(Command::new("sha256sum")
        .current_dir(fixture.path())
        .args(["a-first", "z-last"]));
    assert_eq!(
        fs::read(fixture.path().join("SHA256SUMS")).unwrap(),
        expected.stdout
    );
    fixture.verify("SHA256SUMS");
}

#[test]
fn file_mode_and_missing_key() {
    let fixture = SigningFixture::new();
    fs::write(fixture.path().join("node-release.json"), b"{}").unwrap();

    for mode in ["file", "sums"] {
        let output = fixture
            .signer()
            .env_remove("GOBBY_RELEASE_SIGNING_KEY")
            .args([mode, "node-release.json"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{mode} accepted a missing key");
        assert!(!fixture.path().join("SHA256SUMS").exists());
        assert!(!fixture.path().join("SHA256SUMS.sig").exists());
        assert!(!fixture.path().join("node-release.json.sig").exists());
    }

    run(fixture.signer().args(["file", "node-release.json"]));
    fixture.verify("node-release.json");
}

#[cfg(unix)]
mod bundle {
    use super::{SigningFixture, run};
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const TARGETS: [(&str, &str); 4] = [
        ("Darwin-arm64", "aarch64-apple-darwin"),
        ("Darwin-x86_64", "x86_64-apple-darwin"),
        ("Linux-x86_64", "x86_64-unknown-linux-gnu"),
        ("Linux-aarch64", "aarch64-unknown-linux-gnu"),
    ];
    const MEMBERS: [(&str, &str, &str); 6] = [
        ("gobby", "gclient", "gobby-client"),
        ("gdaemon", "gdaemon", "gobby-daemon"),
        ("gcode", "gcode", "gobby-code"),
        ("ghook", "ghook", "gobby-hooks"),
        ("gmcp", "gmcp", "gobby-mcp"),
        ("gterm", "gterm", "gobby-terminal"),
    ];
    const VERSION: &str = "1.2.3";
    const IDENTITY: &str = r#"{"runner_protocol":1,"baseline_version":2,"latest_version":3,"baseline_checksum":"base","latest_checksum":"latest","assets_root_hash":"root"}"#;

    fn executable(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn fixture(incoherent: bool) -> SigningFixture {
        let fixture = SigningFixture::new();
        run(Command::new("jq").arg("--version"));
        let root = fixture.path();
        let scripts = root.join("scripts/release");
        fs::create_dir_all(&scripts).unwrap();
        let original = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/release");
        for name in ["node_bundle.sh", "sign_release.sh"] {
            fs::copy(original.join(name), scripts.join(name)).unwrap();
        }
        let key = root.join("crates/gdaemon/assets/release-signing.pub");
        fs::create_dir_all(key.parent().unwrap()).unwrap();
        fs::copy(root.join("public.pem"), key).unwrap();

        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        let packages: Vec<_> = MEMBERS
            .iter()
            .map(|(_, _, package)| json!({"name": package, "version": VERSION}))
            .collect();
        executable(
            &bin.join("cargo"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' '{}'\n",
                json!({"packages": packages})
            ),
        );
        executable(
            &bin.join("gh"),
            r#"#!/bin/sh
set -eu
[ "$1" = release ] && [ "$2" = download ]
tag=$3
shift 3
until [ "$1" = --dir ]; do shift; done
cp "$FIXTURE_RELEASES/$tag/"* "$2/"
"#,
        );
        let upstream = root.join("upstream");
        fs::create_dir(&upstream).unwrap();
        let payload = root.join("payload");
        fs::create_dir(&payload).unwrap();
        for (binary, tag_prefix, _) in MEMBERS {
            let script = if binary == "gdaemon" {
                format!(
                    "#!/bin/sh\ncase \"$1\" in\nschema) printf '%s\\n' '{IDENTITY}' ;;\nnode) printf '%s\\n' '{{\"release\":\"{VERSION}\",\"contract\":42}}' ;;\n*) exit 1 ;;\nesac\n"
                )
            } else if binary == "ghook" && incoherent {
                format!(
                    "#!/bin/sh\nprintf '%s\\n' '{}'\n",
                    IDENTITY.replace("\"root\"", "\"wrong\"")
                )
            } else {
                format!("#!/bin/sh\nprintf '%s\\n' '{IDENTITY}'\n")
            };
            executable(&payload.join(binary), &script);
            let release_dir = if binary == "gdaemon" {
                root.to_path_buf()
            } else {
                let path = upstream.join(format!("{tag_prefix}-v{VERSION}"));
                fs::create_dir(&path).unwrap();
                path
            };
            let mut assets = Vec::new();
            for (_, triple) in TARGETS {
                let name = format!("{binary}-{triple}.tar.gz");
                run(Command::new("tar")
                    .arg("-czf")
                    .arg(release_dir.join(&name))
                    .arg("-C")
                    .arg(&payload)
                    .arg(binary));
                assets.push(name);
            }
            if binary != "gdaemon" {
                fs::write(
                    release_dir.join("release-tag"),
                    format!("{tag_prefix}-v{VERSION}\n"),
                )
                .unwrap();
                run(fixture
                    .signer()
                    .current_dir(release_dir)
                    .arg("sums")
                    .arg("release-tag")
                    .args(assets));
            }
        }
        fixture
    }

    fn assembler(fixture: &SigningFixture, mode: &str, tag: &str) -> Command {
        let root = fixture.path();
        let path = std::env::var_os("PATH").expect("fixture PATH set");
        let path = std::env::join_paths(
            std::iter::once(root.join("bin")).chain(std::env::split_paths(&path)),
        )
        .expect("prepend fake tools to PATH");
        let mut command = Command::new("bash");
        command
            .current_dir(root)
            .args(["scripts/release/node_bundle.sh", mode, "--tag", tag])
            .env("PATH", path)
            .env("FIXTURE_RELEASES", root.join("upstream"))
            .env_remove("GOBBY_RELEASE_SIGNING_KEY");
        if mode == "seal" {
            let hash =
                run(Command::new("sha256sum").arg(root.join("node-inputs/node-release.json")));
            command
                .env("GOBBY_RELEASE_SIGNING_KEY", &fixture.private_key)
                .env(
                    "NODE_BUNDLE_MANIFEST_SHA256",
                    std::str::from_utf8(&hash.stdout[..64]).unwrap(),
                );
        }
        command
    }

    #[test]
    fn bundles_carry_signed_manifest() {
        let fixture = fixture(false);
        let destination = fixture.path().join("node-inputs");
        fs::create_dir(&destination).unwrap();
        let collision = assembler(&fixture, "prepare", "gdaemon-v1.2.3")
            .output()
            .unwrap();
        assert!(
            !collision.status.success(),
            "prepare replaced an existing directory"
        );
        let stderr = String::from_utf8_lossy(&collision.stderr);
        assert!(
            stderr.contains("Bundle input destination already exists"),
            "{stderr}"
        );
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);
        fs::remove_dir(&destination).unwrap();

        run(&mut assembler(&fixture, "prepare", "gdaemon-v1.2.3"));
        assert!(!fixture.path().join("node-release.json.sig").exists());
        let probe = run(&mut assembler(&fixture, "probe", "gdaemon-v1.2.3"));
        assert_eq!(probe.stdout, b"42\n");
        run(assembler(&fixture, "seal", "gdaemon-v1.2.3").env("NODE_BUNDLE_CONTRACT", "42"));
        fixture.verify("node-release.json");
        let root = fixture.path();
        let signed_manifest = fs::read(root.join("node-release.json")).unwrap();
        let manifest: Value = serde_json::from_slice(&signed_manifest).unwrap();
        assert_eq!(manifest["release"], VERSION);
        assert_eq!(manifest["contract"], 42);
        assert_eq!(
            manifest["versions"].as_object().unwrap().len(),
            MEMBERS.len()
        );
        assert_eq!(
            manifest["members"].as_object().unwrap().len(),
            TARGETS.len()
        );
        for (target, _) in TARGETS {
            let extracted = tempfile::tempdir().unwrap();
            run(Command::new("tar")
                .arg("-xzf")
                .arg(root.join(format!("gobby-node-{target}.tar.gz")))
                .arg("-C")
                .arg(extracted.path()));
            let bundle = extracted.path().join("gobby-node");
            assert_eq!(fs::read_dir(&bundle).unwrap().count(), MEMBERS.len() + 2);
            assert_eq!(
                fs::read(bundle.join("node-release.json")).unwrap(),
                signed_manifest
            );
            assert_eq!(
                fs::read(bundle.join("node-release.json.sig")).unwrap(),
                fs::read(root.join("node-release.json.sig")).unwrap()
            );
            for (binary, _, _) in MEMBERS {
                assert_eq!(manifest["versions"][binary], VERSION);
                let asset = bundle.join(binary);
                assert_eq!(
                    asset.metadata().unwrap().permissions().mode() & 0o777,
                    0o755
                );
                let hash = run(Command::new("sha256sum").arg(asset));
                let hash = std::str::from_utf8(&hash.stdout[..64]).unwrap();
                assert_eq!(manifest["members"][target][binary], hash);
            }
        }
    }

    #[test]
    fn seal_refuses_changed_bundle_payload() {
        let fixture = fixture(false);
        let root = fixture.path();
        run(&mut assembler(&fixture, "prepare", "gdaemon-v1.2.3"));
        fs::write(
            root.join("node-inputs/Linux-x86_64/gobby-node/gdaemon"),
            b"changed",
        )
        .unwrap();

        let output = assembler(&fixture, "seal", "gdaemon-v1.2.3")
            .env("NODE_BUNDLE_CONTRACT", "42")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Linux-x86_64/gdaemon"), "{stderr}");
        assert!(!root.join("node-release.json.sig").exists());
    }

    #[test]
    fn bundle_refuses_unverified_or_incoherent_members() {
        for (damage, message) in [
            ("tag", "gdaemon-v9.9.9"),
            ("missing", "gmcp-v1.2.3"),
            ("signature", "gmcp-v1.2.3"),
            ("archive", "gmcp-x86_64-unknown-linux-gnu.tar.gz"),
            ("identity", "ghook"),
            (
                "replay",
                "Signed release identity does not match gmcp-v1.2.3",
            ),
        ] {
            let fixture = fixture(damage == "identity");
            let root = fixture.path();
            let member = root.join("upstream/gmcp-v1.2.3");
            let tag = match damage {
                "tag" => "gdaemon-v9.9.9",
                "missing" => {
                    fs::remove_dir_all(&member).unwrap();
                    "gdaemon-v1.2.3"
                }
                "signature" => {
                    fs::write(member.join("SHA256SUMS.sig"), [0; 64]).unwrap();
                    "gdaemon-v1.2.3"
                }
                "archive" => {
                    fs::write(member.join(message), b"changed archive").unwrap();
                    "gdaemon-v1.2.3"
                }
                "replay" => {
                    fs::write(member.join("release-tag"), b"gmcp-v0.0.1\n").unwrap();
                    let archives = TARGETS.map(|(_, triple)| format!("gmcp-{triple}.tar.gz"));
                    run(fixture
                        .signer()
                        .current_dir(&member)
                        .args(["sums", "release-tag"])
                        .args(archives));
                    "gdaemon-v1.2.3"
                }
                _ => "gdaemon-v1.2.3",
            };
            let output = if damage == "identity" {
                run(&mut assembler(&fixture, "prepare", tag));
                assembler(&fixture, "probe", tag).output().unwrap()
            } else {
                assembler(&fixture, "prepare", tag).output().unwrap()
            };
            assert!(!output.status.success(), "assembler accepted {damage}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(message), "{damage}: {stderr}");
            assert_eq!(root.join("node-inputs").exists(), damage == "identity");
            assert!(!root.join("node-release.json").exists(), "{damage}");
            assert!(!root.join("node-release.json.sig").exists(), "{damage}");
            for (target, _) in TARGETS {
                assert!(
                    !root.join(format!("gobby-node-{target}.tar.gz")).exists(),
                    "{damage}"
                );
            }
        }
    }
}
