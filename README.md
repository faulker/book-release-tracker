<div align="center">

# book-release-tracker

**Get alerted when a new book drops in an audiobook series you follow.**

[![Release](https://img.shields.io/github/v/release/faulker/book-release-tracker?style=flat-square)](https://github.com/faulker/book-release-tracker/releases)
![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey?style=flat-square)
![Built with](https://img.shields.io/badge/built%20with-Rust-orange?style=flat-square)

<!-- SCREENSHOT NEEDED: the web dashboard on /upcoming or /watchlist, with a few series listed -->

</div>

## What it does

book-release-tracker watches your [Audiobookshelf](https://www.audiobookshelf.org/) series and matches them against [Hardcover](https://hardcover.app/). When a new book in a series you own is released or announced, it tells you. A web dashboard shows what's upcoming, what's new, and which series need a manual match.

[Project page on sleepymagpie.com](https://sleepymagpie.com/tools/book-release-tracker.html)

## Why use it

- 🔔 **Alerts where you are.** Get a log line, an [ntfy](https://ntfy.sh/) push, or an email.
- 📊 **A simple dashboard.** See upcoming books, new releases, and your watchlist in the browser.
- 🎯 **Only your series.** It tracks what is already in your Audiobookshelf library.
- 🪶 **One small binary.** Runs as a daemon or from cron, with a local SQLite database.

## Install

Download the tarball for your platform (macOS ARM64, Linux x86_64, Linux ARM64) from the [releases page](https://github.com/faulker/book-release-tracker/releases), unpack it, and run the binary.

Or build from source (needs [Rust](https://www.rust-lang.org/tools/install)):

```bash
git clone https://github.com/faulker/book-release-tracker.git
cd book-release-tracker
cargo build --release   # binary is at target/release/book-release-tracker
```

<details>
<summary>Updating</summary>

```bash
book-release-tracker update --check   # see if a newer release exists
book-release-tracker update           # install it over the current binary
```

</details>

## Quick start

1. Get an Audiobookshelf API key (**Settings -> Users**) and a Hardcover token ([account API page](https://hardcover.app/account/api)).
2. Copy the example config and fill in `audiobookshelf.base_url`, `audiobookshelf.api_key`, and `hardcover.token`.
3. Run it, then open `http://127.0.0.1:8091`.

```bash
cp config.example.toml config.toml
book-release-tracker daemon
```

For cron, use `book-release-tracker check` instead.

<img src="docs/images/demo.gif" alt="book-release-tracker demo" width="720">

More: [User guide](docs/GUIDE.md) · [Config reference](docs/CONFIG.md)

## Development

```bash
cargo build --release
cargo test
```

See [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) for releases, cross-compiling, and linting.

---

<div align="center">
<sub>Made by <a href="https://github.com/faulker">Winter Faulk</a> · <a href="https://github.com/faulker?tab=repositories">More projects</a></sub>
</div>
