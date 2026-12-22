<p align="center">
  <img src="data/repo/logo.png" width="120" alt="KiteMail logo">
</p>

<h1 align="center">KiteMail</h1>

<p align="center">
  A native Windows desktop email client built with Rust, GPUI, and WebView2.
</p>

<p align="center">
  <a href="https://github.com/ISuuuu/KiteMail/releases">Releases</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="https://github.com/ISuuuu/KiteMail/issues">Issues</a> ·
  <a href="README.zh-CN.md">简体中文</a>
  <br>
  <img alt="Platform: Windows x64" src="https://img.shields.io/badge/platform-Windows%20x64-0078D4">
  <img alt="License: AGPL-3.0-or-later" src="https://img.shields.io/badge/license-AGPL--3.0--or--later-blue">
</p>

---

**KiteMail** is a fast, privacy-focused native email client for Windows, built with Rust, GPUI (`gpui-kit`), and Microsoft Edge WebView2. It sends no telemetry or analytics.

> [!NOTE]
> **Project Independence**: **KiteMail** (originally forked from the Linux GNOME email client [hyprlab/hylki](https://github.com/hyprlab/hylki)) is developed and maintained as an independent native Windows email client. It lives in [`crates/`](crates/) with its own architecture and `0.x` release cycle, independent from the upstream Linux `1.x` series.

## Features

- **Multi-Account & Protocols**: Manage multiple accounts with IMAP / SMTP (including IMAP IDLE push and scheduled sync), POP3 / SMTP, JMAP, and Microsoft 365 / Outlook OAuth2 (Microsoft Graph), plus Maildir / Mbox local archive import and export. Includes built-in presets for QQ Mail, NetEase 163/126, Tencent Exmail, Aliyun Enterprise Mail, Gmail, iCloud, Yahoo, Fastmail, Proton Mail Bridge, and more.
- **Native GPUI Interface**: Responsive three-pane layout (collapsible sidebar, message list, and reader) with configurable reader placement (right, bottom, or hidden), Focus Mode, adaptive narrow rail on half-screen windows, 7 color themes with Light/Dark/System modes, global UI scaling, app icon variants, single-instance activation, `mailto:` protocol association, and system tray minimization.
- **Secure WebView2 Reader**: Renders HTML messages inside WebView2 with remote images blocked by default (loadable on demand), external request headers and `Referrer` stripped, and sanitized links opened in your default browser. Supports RFC-header conversation threading, quote folding, inline images, contact photos and sender logos, standalone reader windows, print preview, and `Authentication-Results` verification badges.
- **Rich Composing & Productivity**: Four editing modes (including rich HTML, Markdown, and plain text), HTML signature sanitization and import, inline reply, standalone compose windows, auto-saved drafts, scheduled send, and restart-safe Undo Send. Includes full-text search, multi-criteria filtering, automated filter rules, smart folders with a visual query builder, an attachment gallery, contacts management (with contact photos, VCF/CSV import & export, and CardDAV sync), Command Palette (`Ctrl+K`; actions list `Ctrl+Shift+K`), and optional single-key shortcuts.
- **OpenPGP & Privacy Controls**: GnuPG-powered OpenPGP signing, verification, and encryption (for both IMAP/SMTP and Outlook Graph inline PGP, with per-message override toggles, passphrase unlock, local key generation, and `.asc`/`.gpg` import/export), fail-closed app passcode lock (idle, background, and system lock triggers), sender blocklists, spoofing warnings, and configurable read-receipt policies.
- **Translation & Cloud Attachments**: Built-in message and compose translation across multiple engines including OpenAI-compatible endpoints (with in-place HTML translation), plus large-attachment upload and share-link replacement for Nextcloud, WebDAV, Amazon S3, and Dropbox.
- **Per-Account Storage & Portable Mode**: Separates global metadata (`global.db`) from per-account storage (`mail.db` index, lazy-loaded `content.db` bodies, and bucketed attachments). Supports custom mail storage directories with migration/reuse and full portable isolation via `portable.flag`.
- **Security, Proxy & In-App Updates**: Stores passwords and OAuth tokens in Windows Credential Manager and routes IMAP/SMTP/HTTP traffic through Windows system proxy settings (WinHTTP / PAC / env) or manual HTTP / SOCKS5 proxies with TLS 1.2+ enforcement. Built-in updater verifies Ed25519 manifest signatures and SHA-256 checksums, honors system root certificates, supports resumable downloads, and isolates Beta prereleases from the stable update channel.

## Installation

Download the latest Windows x64 release from [GitHub Releases](https://github.com/ISuuuu/KiteMail/releases):

- **Installer (`KiteMail_<version>_x64-setup.exe`)**: NSIS installer targeting `%LOCALAPPDATA%\KiteMail` by default. Configuration and local data are stored in `%LOCALAPPDATA%\KiteMail\`, with silent in-app updates.
- **Portable (`KiteMail_v<version>_portable.zip`)**: Extract and run. Includes `portable.flag` so configuration and global state stay inside a sibling `data\` directory, with in-place updates and optional custom mail storage paths.

To preview the UI without adding a real email account, launch `kitemail.exe` with `--demo`.

## Building from Source

### Prerequisites

- Windows x64
- [Rust toolchain](https://rustup.rs/) (`x86_64-pc-windows-msvc`)
- Microsoft Edge WebView2 Runtime (preinstalled on modern Windows 10/11)

### Commands

```pwsh
git clone https://github.com/ISuuuu/KiteMail.git
cd KiteMail

# Format, check, and run unit tests
cargo fmt --all -- --check
cargo check --workspace --locked
cargo test --workspace --locked

# Optional: enable pre-commit auto-formatting hook
git config core.hooksPath .githooks

# Run in development mode
cargo run -p kitemail --bin kitemail

# Build release binary
cargo build -p kitemail --bin kitemail --release --target x86_64-pc-windows-msvc --locked
```

## Repository Layout

- [`crates/`](crates/): Rust workspace crates ([`crates/app`](crates/app) `kitemail` desktop UI and [`crates/mail-core`](crates/mail-core) `kitemail-mail-core` library)
- [`.github/`](.github/): Windows x64 CI/CD workflow and NSIS installer script
- [`data/`](data/): App icons, welcome wordmarks, brand/SVG assets, and contributor lists
- [`tools/release-notes.sh`](tools/release-notes.sh): Release notes generator for GitHub Releases
- [`docs/`](docs/): Licensing notices, upstream credits, and security policy
- [`CHANGELOG.md`](CHANGELOG.md): Windows client release history and earlier upstream changelog

## Contributing & Support

Bug reports, feature suggestions, and pull requests are welcome on [GitHub Issues](https://github.com/ISuuuu/KiteMail/issues). For security vulnerabilities, please see [docs/SECURITY.md](docs/SECURITY.md).

## License & Acknowledgments

- Licensed under the **GNU Affero General Public License v3.0 or later** ([AGPL-3.0-or-later](LICENSE)).
- Originally forked from [hyprlab/hylki](https://github.com/hyprlab/hylki) (© 2026 Hyprlab). App icon and wordmark by [Yiannis Ioannides](https://github.com/yioannides). See [data/CONTRIBUTORS](data/CONTRIBUTORS), [data/TRANSLATORS](data/TRANSLATORS), and [docs/CREDITS.md](docs/CREDITS.md) for upstream contributors and translators.
- Third-party notices and bundled assets are listed in [docs/LICENSE.md](docs/LICENSE.md).
