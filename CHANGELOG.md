# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- Read recovery from stale cached connections: when a read returns recoverable per-item HRESULTs (for example Yokogawa CSHIS_OPC `0xC0041F47`, where every item of one restarted station stays Bad on the cached connection while siblings stay Good), the worker now evicts the connection, reconnects, and retries the read once, with per-`(ProgID, HRESULT)` 60s/300s/900s cooldown suppression and `healed`/`episode_secs` logging. Writes are never retried on per-item errors. Field context and deployment experiment plan: TUNE-10, bytehound-labs/opc-cli#28.

### Added

- Added runtime inventory batch-size control for bounded native browse slices.
- Added `NOTICE` and `PROVENANCE.md` documenting fork lineage and third-party attribution.

### Changed

- Marked the `opc-cli` TUI package `publish = false` because the crates.io package name belongs to the upstream project (wends155/opc-cli); the client library remains separately named `bytehound-opc-da-client`.
- Added a ByteHound Corp. copyright line to `LICENSE` alongside the retained upstream notice.

## [0.2.1] - 2026-08-12

### Fixed
- **docs.rs Build Failure**: Added `cargo-args = ["--bin", "opc-cli"]` to `[package.metadata.docs.rs]` in `opc-cli/Cargo.toml` so docs.rs explicitly targets the binary executable (`src/main.rs`) instead of defaulting to a non-existent `--lib` target.

## [0.2.0] - 2026-08-12

### Added
- **crates.io Publication**: Published `opc-cli` and `opc-da-client` to `crates.io`.
- **Standalone `windows-rs` Integration**: `opc-da-client` fully internalized raw `windows-bindgen` COM definitions into `src/bindings/`, eliminating external unmaintained bindings crates.
- **Windows 7 / Server 2008 R2 Polyfill Bundle**: Built legacy release packaging pipeline (`package-win7`) producing static PE binaries bundled with `#![no_std]` polyfills (`WaitOnAddress`, `RtlGenRandom`, WinRT error stubs).
- **Quality Pipeline & Automation**: Added PowerShell-driven automated quality verification (`verify.ps1`), release packager (`package.ps1`), and clean merge workflow (`Merge-ToMain.ps1`).

### Changed
- Synchronized workspace versions for `opc-cli` and `opc-da-client` at `0.2.0`.
- Internalized `ComGuard` into `opc-da-client` crate-private scope. COM MTA apartment initialization and thread affinity are managed transparently by a background worker thread.
- Enforced LF line endings across Rust source files with `.gitattributes` and `rustfmt.toml`.
- Replaced machine-specific MSVC linker overrides in `.cargo/config.toml` with standard Cargo MSVC toolchain auto-discovery.

### Fixed
- Fixed phantom `E_POINTER` error cascades from null PWSTR values in `StringIterator` (OPC-BUG-001).
- Prevented potential silent array truncation in OPC DA tag read/write handling.
