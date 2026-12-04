//! End-to-end tests for the self-update command against a mocked GitHub API.

use book_release_tracker::update::{self, Outcome};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const REPO: &str = "faulker/book-release-tracker";
const TARGET: &str = "x86_64-unknown-linux-musl";

/// Builds a release tarball containing a fake binary with `contents`.
fn tarball(contents: &[u8]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = tar::Builder::new(gz);
    let mut header = tar::Header::new_gnu();
    header.set_size(contents.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    builder
        .append_data(&mut header, "book-release-tracker", contents)
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

/// Mounts a latest-release response for `tag` with a tarball and checksum
/// file; `checksum` overrides the real hash to simulate tampering.
async fn mount_release(server: &MockServer, tag: &str, tar: &[u8], checksum: Option<&str>) {
    let asset = update::asset_name(tag, TARGET);
    let hash = checksum
        .map(str::to_string)
        .unwrap_or_else(|| update::sha256_hex(tar));
    let body = serde_json::json!({
        "tag_name": tag,
        "assets": [
            { "name": asset, "browser_download_url": format!("{}/dl/asset", server.uri()) },
            { "name": "checksums-sha256.txt", "browser_download_url": format!("{}/dl/sums", server.uri()) },
        ]
    });
    Mock::given(method("GET"))
        .and(path(format!("/repos/{REPO}/releases/latest")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/dl/asset"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(tar.to_vec()))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/dl/sums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!("{hash}  {asset}\n")))
        .mount(server)
        .await;
}

#[tokio::test]
async fn up_to_date_leaves_binary_alone() {
    let server = MockServer::start().await;
    mount_release(&server, "v0.1.0", &tarball(b"new"), None).await;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("book-release-tracker");
    std::fs::write(&exe, b"old").unwrap();

    let out = update::run(&server.uri(), REPO, "0.1.0", TARGET, &exe, false)
        .await
        .unwrap();
    assert_eq!(
        out,
        Outcome::UpToDate {
            current: "0.1.0".into()
        }
    );
    assert_eq!(std::fs::read(&exe).unwrap(), b"old");
}

#[tokio::test]
async fn check_only_reports_without_installing() {
    let server = MockServer::start().await;
    mount_release(&server, "v0.2.0", &tarball(b"new"), None).await;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("book-release-tracker");
    std::fs::write(&exe, b"old").unwrap();

    let out = update::run(&server.uri(), REPO, "0.1.0", TARGET, &exe, true)
        .await
        .unwrap();
    assert_eq!(
        out,
        Outcome::Available {
            current: "0.1.0".into(),
            latest: "0.2.0".into()
        }
    );
    assert_eq!(std::fs::read(&exe).unwrap(), b"old");
}

#[tokio::test]
async fn newer_release_replaces_binary() {
    let server = MockServer::start().await;
    mount_release(&server, "v0.2.0", &tarball(b"new-binary"), None).await;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("book-release-tracker");
    std::fs::write(&exe, b"old").unwrap();

    let out = update::run(&server.uri(), REPO, "0.1.0", TARGET, &exe, false)
        .await
        .unwrap();
    assert_eq!(
        out,
        Outcome::Updated {
            from: "0.1.0".into(),
            to: "0.2.0".into()
        }
    );
    assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "new binary should be executable");
    }
}

#[tokio::test]
async fn checksum_mismatch_aborts() {
    let server = MockServer::start().await;
    let bad = "0".repeat(64);
    mount_release(&server, "v0.2.0", &tarball(b"evil"), Some(&bad)).await;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("book-release-tracker");
    std::fs::write(&exe, b"old").unwrap();

    let err = update::run(&server.uri(), REPO, "0.1.0", TARGET, &exe, false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("checksum mismatch"), "{err:#}");
    assert_eq!(std::fs::read(&exe).unwrap(), b"old");
}

#[tokio::test]
async fn missing_platform_asset_errors() {
    let server = MockServer::start().await;
    mount_release(&server, "v0.2.0", &tarball(b"new"), None).await;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("book-release-tracker");
    std::fs::write(&exe, b"old").unwrap();

    let err = update::run(
        &server.uri(),
        REPO,
        "0.1.0",
        "riscv64-unknown-linux-musl",
        &exe,
        false,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("has no asset"), "{err:#}");
}
