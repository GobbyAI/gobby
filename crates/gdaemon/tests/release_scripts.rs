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
        let openssl = run(Command::new("openssl").arg("version"));
        assert!(
            String::from_utf8_lossy(&openssl.stdout).starts_with("OpenSSL 3."),
            "release script tests require OpenSSL 3 on PATH"
        );
        run(Command::new("sha256sum").arg("--version"));
        run(Command::new("openssl").current_dir(directory.path()).args([
            "genpkey", "-algorithm", "ED25519", "-out", "private.pem",
        ]));
        run(Command::new("openssl").current_dir(directory.path()).args([
            "pkey", "-in", "private.pem", "-pubout", "-out", "public.pem",
        ]));
        let private_key = fs::read_to_string(directory.path().join("private.pem"))
            .expect("read throwaway signing key");
        Self { directory, private_key }
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    fn signer(&self) -> Command {
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/release/sign_release.sh");
        let mut signer = Command::new("bash");
        signer.arg(script).current_dir(self.path());
        signer.env("GOBBY_RELEASE_SIGNING_KEY", &self.private_key);
        signer
    }

    fn verify(&self, path: &str) {
        run(Command::new("openssl").current_dir(self.path()).args([
            "pkeyutl", "-verify", "-pubin", "-inkey", "public.pem", "-rawin", "-in", path,
            "-sigfile", &format!("{path}.sig"),
        ]));
    }
}

#[test]
fn sums_signature_verifies() {
    let fixture = SigningFixture::new();
    fs::write(fixture.path().join("z-last"), b"last").unwrap();
    fs::write(fixture.path().join("a-first"), b"first").unwrap();

    run(fixture.signer().args(["sums", "z-last", "a-first"]));

    let expected = run(Command::new("sha256sum").current_dir(fixture.path()).args([
        "a-first", "z-last",
    ]));
    assert_eq!(fs::read(fixture.path().join("SHA256SUMS")).unwrap(), expected.stdout);
    fixture.verify("SHA256SUMS");
}

#[test]
fn file_mode_and_missing_key() {
    let fixture = SigningFixture::new();
    fs::write(fixture.path().join("node-release.json"), b"{}").unwrap();

    for mode in ["file", "sums"] {
        let output = fixture.signer().env_remove("GOBBY_RELEASE_SIGNING_KEY")
            .args([mode, "node-release.json"]).output().unwrap();
        assert!(!output.status.success(), "{mode} accepted a missing key");
        assert!(!fixture.path().join("SHA256SUMS").exists());
        assert!(!fixture.path().join("SHA256SUMS.sig").exists());
        assert!(!fixture.path().join("node-release.json.sig").exists());
    }

    run(fixture.signer().args(["file", "node-release.json"]));
    fixture.verify("node-release.json");
}
