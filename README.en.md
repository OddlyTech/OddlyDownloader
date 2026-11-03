# OddlyDownloader

[简体中文](README.md) · [Development plan](docs/开发计划.md)

OddlyDownloader is a desktop downloader for Windows, macOS and Linux, built with Rust, GPUI and librqbit. It aims to provide IDM-style HTTP/FTP downloads, BitTorrent support and a modern task list.

**The P2 desktop task interface is under development. The complete desktop application is not ready for daily use.** P0 desktop and external checks and P1 performance and platform criteria remain open. The persistent CLI connects HTTP/FTP transfers, SQLite and private local IPC; the desktop is being integrated with the same service. The browser component remains an isolated probe. See the [development log](docs/开发日志.md) for verified progress and the plan for acceptance criteria.

## Build

Install [Rust](https://rustup.rs/), then run these commands from the repository. The toolchain is pinned in `rust-toolchain.toml`.

```sh
cargo run -p od-cli --locked -- info
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo deny --locked check advisories bans licenses sources
python scripts/check-headless-deps.py
node --test extension/tests/*.test.js
python scripts/verify-vendor.py
```

Windows requires the MSVC C++ build tools. macOS requires Xcode Command Line Tools. Linux requires the system libraries listed in [.github/workflows/ci.yml](.github/workflows/ci.yml).

`cargo run -p od-app --locked -- --locale en-US` opens the development desktop with real tasks; see the [desktop guide](docs/桌面使用.md) for current features and remaining work. Agents operating a shared machine must obtain a time window from the maintainer before opening desktop or browser windows. Automated tests use virtual windows. Add `--probe` for the independent synthetic-list probe; see the [desktop checklist](docs/P0桌面验证.md).

Add `--tray-probe` to test the tray menu, reopening the window after closing it, and quitting. Linux uses the KSNI / D-Bus backend and needs a StatusNotifier host; WSLg may not provide one.

Machine-specific build paths belong in the ignored `.cargo/config.toml`. Never run `cargo clean` without a package selected by `-p`, as the build cache may be shared with other projects.

## Persistent CLI

Build with `cargo build -p od-cli --locked`, then run `od-cli` from the output directory. Replace the example URL and task ID below:

```sh
od-cli add "https://example.test/file.zip" --dir downloads --queued
od-cli list
od-cli resume 1
od-cli info 1
od-cli pause 1
od-cli refresh 1 "https://example.test/renewed-file.zip" --paused
od-cli remove 1
od-cli restore 1
od-cli settings --max-parallel 3 --connections 8
od-cli shutdown
```

Commands share a background engine that starts without a window when needed. Use `--data-dir <directory>` for an isolated profile, or `--no-start` to require an existing engine. JSON responses omit source query strings and credentials. Pause and shutdown wait for pending writes. Remove keeps files unless `--delete-files` is specified.

IDM syntax is supported: `od-cli /d URL /p downloads /f file.zip /a` saves a paused task, `/s` starts the default queue, and `/n` suppresses successful output. Switches are case insensitive. Put global options such as `--data-dir` before IDM switches. Queue startup respects concurrency limits and excludes completed and removed tasks.

Persistent HTTP/HTTPS tasks use adaptive connections, shared per-host/global budgets and host experience saved across restarts. Use `--connections` to fix the connection count. `refresh` updates a paused or failed task and resumes only when the new source matches the checkpoint's length and strong validator; mismatches preserve partial data. Add `--paused` to save without starting. File locking, free-space checks and `--allocation sparse|full` are supported.

When `--name` is omitted, the first response selects a filename from Content-Disposition, the final URL and MIME type. Conflicts use numbered names, and the category follows the selected name. Explicit names and existing checkpoint paths stay unchanged.

Both `add` and the single-transfer `http` command accept `--checksum md5:<hex>|sha1:<hex>|sha256:<hex>`. Files are published only after a match; mismatches keep partial data. Persistent tasks apply platform origin marks before publication and during recovery. Windows is verified; macOS/Linux runtime checks remain open.

Use `add --headers-stdin` / `--headers-file` to supply a JSON object of request headers, or `headers <id>` to replace headers on an inactive task. `headers <id> --clear` removes them. All manual values are encrypted, scoped to the original origin and cleared after completion, removal or a cross-origin source refresh.

`login set <URL-prefix> <username> --password-stdin|--password-file` stores a site login; `login list` and `login remove <id>` inspect or remove it. Passwords remain in the system keychain, and HTTP supports Basic/Digest authentication. Linux needs Secret Service and the libdbus development libraries. Windows native storage and cleanup are verified.

Use `settings --proxy system|direct|<proxy-URL>` for defaults or `add --proxy` for a task. HTTP, HTTPS, `socks5` (local DNS) and `socks5h` (proxy DNS) are supported. `proxy-login set <proxy-URL> <username> --password-stdin|--password-file` stores a separate proxy account; list/remove are also available. Proxy URLs reject embedded credentials. Existing tasks retain the routing selected at creation. See the [authentication and proxy report](docs/调研/P1认证与代理-2026-10-31.md) for static system settings and PAC limitations.

Persistent `add` supports HTTP/HTTPS/FTP/FTPS. `ftps:` uses explicit AUTH TLS on port 21 by default. FTP parallel transfers and resume require a known size, REST, and a server SHA-256 HASH or a user checksum; otherwise transfers use one stream. Both control and data connections use the selected proxy. Anonymous and saved site logins are supported; implicit port-990 FTPS remains unsupported. See the [FTP/FTPS validation](docs/调研/P1FTP与FTPS-2026-10-31.md) for coverage. The independent CLI dependency audit clears all temporary P0 maintenance-advisory exceptions.

## P0 entry points

```sh
# Loopback fixture: three runs each with one/eight connections, byte verification and JSON output.
cargo run -p od-cli --locked -- http-bench --mib 64 --rate-mib 4 --runs 3
# Generate extension folders without opening a browser or installing a host.
cargo run -p xtask --locked -- extension-probe
```

`od-cli http <URL> --out <file> --connections 4` remains a single-transfer experiment that does not use the task database or overwrite completed files. The adaptive connection controller is not wired into this entry point yet.

`od-cli bt-bench <magnet-or-torrent-URL> --profile matrix --runs 3 --seconds 60` explicitly runs a network benchmark. It compares stock settings, tracker injection, peer count, timeouts, request window and the complete fast profile, rotating order between rounds and using a fresh temporary directory per run. Inbound listening, UPnP and uTP require explicit `--listen`, `--upnp` and `--utp` options.

After building `od-app` and `od-nmhost`, run `python scripts/check-native-probe.py --bin-dir <binary-directory>` to check real process framing, a 1 MiB reply, headless sibling-app startup and host continuity. It does not open a window, install an extension or register a native host.

See the [extension instructions](extension/README.md) for builds, permissions and browser checks. Node is used only for offline tests; Python runs the process probe and verifies the vendor copy against a pristine registry source or a supplied `--upstream` directory. Neither is an application runtime dependency.

## Development

Network tests use loopback servers and synthetic fixtures. Public BT benchmarks run only when explicitly invoked. User-facing desktop strings use Fluent. Credentials and URL query strings must never appear in logs. The project has no telemetry and does not bypass DRM.

Read [AGENTS.md](AGENTS.md) and [CONTRIBUTING.md](CONTRIBUTING.md) before contributing. The planned repository is `oddlylabs/oddlydownloader`; it has not been published yet.

## License

Licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE), at your option. Third-party dependencies retain their own licenses and are checked with `cargo deny`. Unmodified MPL transitive dependencies have specific package/version exceptions; see the [license policy](docs/第三方许可.md). The [dependency audit](docs/调研/P0依赖审计-2026-10-31.md) records temporary P0 maintenance advisories and the uTP dependency fix.
