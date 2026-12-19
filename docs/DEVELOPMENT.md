# book-release-tracker development

Build, test, release, and cross-compile notes.

[Back to README](../README.md)

## Build & test

```sh
cargo build            # debug build
cargo build --release   # release build
cargo test              # full test suite (offline; no network or real API keys needed)
cargo clippy -- -D warnings
```

### Releasing

`.github/workflows/release.yml` builds, tests, and publishes a GitHub Release with tarballs for macOS ARM64, Linux x86_64, and Linux ARM64 (Linux builds are static musl binaries, so they run in Alpine/scratch containers; each holds the binary, `config.example.toml`, and this README), plus a `checksums-sha256.txt`.

- **From the Actions tab:** run the Release workflow and pick `patch`, `minor`, or `major`. It bumps from the latest `v*` tag, builds every target, then commits the new version to `Cargo.toml`/`Cargo.lock` on `main` and pushes the tag. Nothing is committed if a build fails.
- **From a tag:** set the version in `Cargo.toml` yourself, then `git tag v1.2.3 && git push origin v1.2.3`.

If `main` is branch-protected, add a `RELEASE_PAT` secret that can push to it. macOS signing and notarization are optional and turn on when the `APPLE_CERTIFICATE_P12`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, and `APPLE_NOTARY_KEY`/`_KEY_ID`/`_ISSUER_ID` secrets are set; without them the macOS binary ships unsigned.

### Building for Linux (from macOS)

The dependency tree is fully static-friendly (rustls for TLS, bundled SQLite), so you can cross-compile a self-contained musl binary that runs on any Linux distro with no runtime dependencies:

```sh
brew install zig
cargo install cargo-zigbuild

scripts/build-linux.sh            # x86_64
scripts/build-linux.sh aarch64    # arm64 (Raspberry Pi, Graviton, etc.)
```

The script wraps `cargo zigbuild`, which you can also run directly:

```sh
cargo zigbuild --release --target x86_64-unknown-linux-musl   # static binary (what the script builds)
cargo zigbuild --release --target x86_64-unknown-linux-gnu    # glibc binary
```

Don't use a plain `cargo build --target ...-linux-...` on macOS. It links with Apple's `ld`, which fails with `ld: unknown options: --as-needed -Bstatic ...`.

The binary lands in `target/<arch>-unknown-linux-musl/release/book-release-tracker` (or `-linux-gnu` for the glibc build). Copy it to the target machine along with your `config.toml` (the `migrations/` directory and web templates are embedded in the binary at compile time). Building natively on a Linux box also works with a plain `cargo build --release`.
