//! Self-update: checks the GitHub releases of `faulker/book-release-tracker`
//! for a newer version and, when one exists, downloads the tarball for this
//! platform, verifies it against the release's `checksums-sha256.txt`, and
//! swaps it in place of the running binary.
//!
//! Asset names must match what `.github/workflows/release.yml` publishes:
//! `book-release-tracker-<tag>-<target>.tar.gz` plus `checksums-sha256.txt`.

use std::io::Read;
use std::path::Path;

use anyhow::{Context, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// GitHub API base used in production; tests point this at a mock server.
pub const GITHUB_API: &str = "https://api.github.com";
/// `owner/repo` the releases are published under.
pub const REPO: &str = "faulker/book-release-tracker";
const BIN_NAME: &str = "book-release-tracker";
const CHECKSUMS_ASSET: &str = "checksums-sha256.txt";

/// The subset of GitHub's release JSON we use.
#[derive(Debug, Deserialize)]
pub struct Release {
    pub tag_name: String,
    pub assets: Vec<Asset>,
}

/// One downloadable file attached to a release.
#[derive(Debug, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
}

/// What `run` did, so the caller can print a message and tests can assert.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    UpToDate { current: String },
    Available { current: String, latest: String },
    Updated { from: String, to: String },
}

/// The release target triple this binary was built for, matching the
/// release matrix. `None` on platforms we don't publish binaries for.
pub fn current_target() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64-apple-darwin")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("x86_64-unknown-linux-musl")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("aarch64-unknown-linux-musl")
    } else {
        None
    }
}

/// Parses `v1.2.3` / `1.2.3` (pre-release or build suffix ignored) into a
/// comparable tuple.
pub fn parse_version(s: &str) -> anyhow::Result<(u64, u64, u64)> {
    let core = s.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next().unwrap_or(core);
    let mut parts = core.split('.').map(|p| p.parse::<u64>());
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(Ok(a)), Some(Ok(b)), Some(Ok(c)), None) => Ok((a, b, c)),
        _ => bail!("not a vX.Y.Z version: {s:?}"),
    }
}

/// Release asset filename for a tag and target triple.
pub fn asset_name(tag: &str, target: &str) -> String {
    format!("{BIN_NAME}-{tag}-{target}.tar.gz")
}

/// Finds the expected SHA-256 (lowercase hex) for `file` in a `shasum -a 256`
/// listing (`<hash>  <name>` per line, name optionally prefixed with `*`).
pub fn find_checksum(listing: &str, file: &str) -> Option<String> {
    listing.lines().find_map(|line| {
        let (hash, name) = line.split_once(char::is_whitespace)?;
        let name = name.trim().trim_start_matches('*');
        (name == file).then(|| hash.to_ascii_lowercase())
    })
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Pulls the `book-release-tracker` binary out of a release `.tar.gz`.
pub fn extract_binary(tarball: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tarball));
    for entry in archive
        .entries()
        .context("could not read release tarball")?
    {
        let mut entry = entry.context("corrupt entry in release tarball")?;
        let path = entry.path().context("bad path in release tarball")?;
        if path.file_name().and_then(|n| n.to_str()) == Some(BIN_NAME) {
            let mut bin = Vec::new();
            entry
                .read_to_end(&mut bin)
                .context("could not read binary from release tarball")?;
            return Ok(bin);
        }
    }
    bail!("release tarball does not contain {BIN_NAME}")
}

/// Replaces the file at `exe` with `new_bin`: writes a sibling temp file with
/// executable permissions, then renames it over the original (atomic on the
/// same filesystem; the running process keeps its already-open image).
pub fn replace_binary(exe: &Path, new_bin: &[u8]) -> anyhow::Result<()> {
    let dir = exe.parent().context("executable has no parent directory")?;
    let tmp = dir.join(format!(".{BIN_NAME}.update"));
    std::fs::write(&tmp, new_bin)
        .with_context(|| format!("could not write {} (permission denied?)", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .context("could not mark new binary executable")?;
    }
    if let Err(e) = std::fs::rename(&tmp, exe) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("could not replace {}", exe.display()));
    }
    Ok(())
}

/// Builds the HTTP client; GitHub's API rejects requests without a User-Agent.
fn client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("book-release-tracker/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("could not build HTTP client")
}

/// GETs `url` and returns the body, failing on a non-2xx status.
async fn download(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("request to {url} failed"))?
        .error_for_status()
        .with_context(|| format!("download of {url} failed"))?;
    Ok(resp.bytes().await.context("download interrupted")?.to_vec())
}

/// Fetches the latest published release of `repo` from `api_base`.
pub async fn latest_release(api_base: &str, repo: &str) -> anyhow::Result<Release> {
    let url = format!(
        "{}/repos/{repo}/releases/latest",
        api_base.trim_end_matches('/')
    );
    client()?
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("could not reach GitHub to check for updates")?
        .error_for_status()
        .context("GitHub returned an error for the latest release")?
        .json::<Release>()
        .await
        .context("could not parse GitHub release response")
}

/// Compares `current` against the latest release and, unless `check_only`,
/// installs it over `exe` for `target`. Fails if the release has no asset for
/// `target` or the download doesn't match its published checksum.
pub async fn run(
    api_base: &str,
    repo: &str,
    current: &str,
    target: &str,
    exe: &Path,
    check_only: bool,
) -> anyhow::Result<Outcome> {
    let release = latest_release(api_base, repo).await?;
    let latest = release.tag_name.trim_start_matches('v').to_string();
    if parse_version(&latest)? <= parse_version(current)? {
        return Ok(Outcome::UpToDate {
            current: current.to_string(),
        });
    }
    if check_only {
        return Ok(Outcome::Available {
            current: current.to_string(),
            latest,
        });
    }

    let wanted = asset_name(&release.tag_name, target);
    let find = |name: &str| {
        release
            .assets
            .iter()
            .find(|a| a.name == name)
            .with_context(|| format!("release {} has no asset {name}", release.tag_name))
    };
    let asset = find(&wanted)?;
    let sums = find(CHECKSUMS_ASSET)?;

    let http = client()?;
    let listing = String::from_utf8(download(&http, &sums.browser_download_url).await?)
        .context("checksum file is not UTF-8")?;
    let expected = find_checksum(&listing, &wanted)
        .with_context(|| format!("{CHECKSUMS_ASSET} has no entry for {wanted}"))?;

    let tarball = download(&http, &asset.browser_download_url).await?;
    let actual = sha256_hex(&tarball);
    if actual != expected {
        bail!("checksum mismatch for {wanted}: expected {expected}, got {actual}");
    }

    let bin = extract_binary(&tarball)?;
    replace_binary(exe, &bin)?;
    Ok(Outcome::Updated {
        from: current.to_string(),
        to: latest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version("v1.2.3").unwrap(), (1, 2, 3));
        assert_eq!(parse_version("0.0.10").unwrap(), (0, 0, 10));
        assert_eq!(parse_version("v2.0.0-rc.1+abc").unwrap(), (2, 0, 0));
        assert!(parse_version("1.2").is_err());
        assert!(parse_version("1.2.3.4").is_err());
        assert!(parse_version("latest").is_err());
    }

    #[test]
    fn version_ordering_is_numeric() {
        assert!(parse_version("0.0.10").unwrap() > parse_version("0.0.9").unwrap());
        assert!(parse_version("1.0.0").unwrap() > parse_version("0.99.99").unwrap());
    }

    #[test]
    fn builds_asset_name() {
        assert_eq!(
            asset_name("v0.1.0", "aarch64-apple-darwin"),
            "book-release-tracker-v0.1.0-aarch64-apple-darwin.tar.gz"
        );
    }

    #[test]
    fn finds_checksum_in_listing() {
        let listing = "AAA  book-release-tracker-v1.0.0-x.tar.gz\nbbb *other.tar.gz\n";
        assert_eq!(
            find_checksum(listing, "book-release-tracker-v1.0.0-x.tar.gz").as_deref(),
            Some("aaa")
        );
        assert_eq!(
            find_checksum(listing, "other.tar.gz").as_deref(),
            Some("bbb")
        );
        assert_eq!(find_checksum(listing, "missing"), None);
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
