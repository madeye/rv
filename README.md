# RV

<img src="assets/app-icon.png" width="128" height="128" alt="RV app icon" align="right">

A native desktop VNC viewer written in Rust with [GPUI](https://www.gpui.rs/). Direct RFB (RFC 6143) connections, address-book chrome, and a session toolbar inspired by RealVNC Classic Viewer / Connect Viewer — original branding, not a RealVNC product.

## Features

- Address book with search, labels, list/grid views, desktop previews, and recents
- Light / dark / system appearance
- Session window with pinned or auto-hide toolbar, F8 menu, and connection info
- Fit / 1:1 (scrollable) / stretch scaling and full screen
- Mouse (left/middle/right, vertical + horizontal wheel), keyboard, Ctrl+Alt+Del and extra keys (Ctrl/Alt/Win/Tab/Esc/Caps — Caps toggles the remote caps-lock)
- Reconnect from the disconnect / error overlay
- Clipboard sync (Latin-1, per RFB)
- VNC Auth, Tight / ZRLE / TRLE / Raw encodings
- Mac Screen Sharing / Apple Remote Desktop (ARD) login using the **Username** and **Password** fields in connection properties. ARD encrypts credentials, but requires no legacy VNC password setting on the Mac. Use **Let server choose**; **Always on** still requires VeNCrypt session TLS.
- VeNCrypt TLS: `TLSVnc` / `TLSNone` (anonymous TLS, TigerVNC's default) via OpenSSL, `X509Vnc` / `X509None` via rustls with WebPKI roots. `Let server choose` picks encryption automatically when the server offers nothing else
- Passwords stored in the OS keychain
- Touch ID for saved passwords in signed macOS builds (with macOS password fallback)

## Language and updates / 语言与更新

Choose **System**, **English**, or **简体中文** under **Preferences → Language**.
The choice is saved and applies to open session windows. Release builds check
the latest stable [GitHub release](https://github.com/madeye/rv/releases) at startup.
In Preferences, you can also check manually and install an available update.
RV verifies the download against the release's SHA-256 checksums before
replacing the installed copy. Reopen RV when convenient to finish updating.

在 **偏好设置 → 语言** 中可选择 **跟随系统**、**English** 或 **简体中文**。设置会保存，并立即应用到已打开的会话窗口。
发布版启动时会检查 GitHub 上的最新稳定版，也可以在偏好设置中手动检查和安装。RV 会先校验安装包的 SHA-256，再替换已安装的应用。
安装完成后，重新打开 RV 即可使用新版本。

On macOS, copy RV out of the disk image before updating. A Developer ID-signed
installation accepts only updates that satisfy its existing code-signing
requirement. / macOS 上请先把 RV 从磁盘映像复制到可写目录。使用 Developer ID 签名的安装只接受符合原有签名要求的更新。

## Build

```bash
cargo run -p rv-app --release
```

Connect to a local server such as TigerVNC, TightVNC, x11vnc, QEMU, or `rustvncserver` on `127.0.0.1:5900`, or pass a target on the command line:

```bash
rv 10.0.0.8          # port 5900
rv pi.local:1        # display 1 → port 5901 (numbers below 100 are displays)
rv pi.local::5901    # explicit port
rv [2001:db8::1]:2   # IPv6
```

## Keyboard shortcuts

| Address book | | Session | |
| --- | --- | --- | --- |
| ⌘N | New connection | F8 | Session menu |
| ⌘F | Search | ⇧⌘F | Full screen |
| ⌘L | Toggle list / grid | ⌘W | Close window |
| ⌘I | Properties | | |
| ⌘D | Duplicate | | |
| ⌘B | Toggle sidebar | | |
| ⌘, | Preferences | | |
| ↩ / ⌫ | Connect / delete selected | | |

Ctrl / Alt / ⌘ are forwarded to the remote desktop while a session has focus.

## Tests

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

CI runs these checks and builds the app on macOS, Linux, and Windows, each on
x86_64 and ARM64 native runners. It runs for pull requests and pushes to `main`
or `master`, and can also be started manually.

The UI tests render and dispatch keyboard/mouse events through GPUI's test
platform, without native windows, a display server, or a GPU. They use temporary
address books and an in-memory VNC peer, covering form validation and saving,
busy controls, search, keyboard forwarding, pointer mapping, and cursor restoration.
Run just these tests with:

```bash
cargo test -p rv-app --locked offscreen_
```

A mock RFB server for manual testing lives in `crates/rv-session/examples/mock_server.rs`:

```bash
RV_MOCK_SIZE=1280x800 RV_MOCK_RECTS=8 cargo run -p rv-session --example mock_server 127.0.0.1:5999
RV_DATA_DIR=/tmp/rv-scratch cargo run -p rv-app -- 127.0.0.1:5999
```

`RV_DATA_DIR` overrides the address-book location (default: the platform data directory).

To test Mac authentication locally:

```sh
RV_MOCK_ARD=1 cargo run -p rv-session --example mock_server 127.0.0.1:5999
```

Connect to `127.0.0.1:5999` with username `test-user` and password `test-password`
(or set `RV_MOCK_USERNAME` / `RV_MOCK_PASSWORD` on the server). The mock offers
`ARD, 33, 36, 35`, decrypts and validates both credentials, and rejects incorrect
logins. ARD mode takes precedence over `RV_MOCK_TLS`. Automated TCP tests cover
accepted/rejected logins, missing credentials, desktop frames, and input after
authentication; malformed DH parameters and credential byte limits have unit tests.

## macOS signing and Touch ID

Touch ID-protected passwords require a Developer ID-signed app and a matching macOS
Developer ID provisioning profile for `io.github.madeye.rv`. Package a release build with:

```bash
cargo build --release -p rv-app --locked
python3 scripts/package-macos.py \
  --binary target/release/rv --output target/release/RV.app \
  --identity "$RV_SIGN_IDENTITY" --profile "$RV_PROVISION_PROFILE"
```

The packager embeds the profile, derives the app's Keychain entitlements from it,
and verifies the signature. Omit both signing arguments for an ad-hoc bundle;
ad-hoc builds and plain `cargo run` cannot access protected saved passwords. VNC
connections with **Remember password** turned off still work in those builds.

On first use, existing login-Keychain passwords are copied into the protected
Keychain, then removed from the old store. macOS may request the login password
once to authorize reading an old entry. Later reads use Touch ID when available;
macOS retains its password fallback for unavailable or locked-out biometrics.
Cancelling authentication cancels the connection attempt. Editing connection
settings leaves saved passwords untouched unless a replacement is entered.

For a manual authentication check, run `cargo build -p rv-core --example keychain_roundtrip`,
package `target/debug/examples/keychain_roundtrip` with the
same signing arguments, and run that bundle's `Contents/MacOS/rv` executable. The
check creates, updates, authenticates, and removes a temporary test credential.

## Layout

| Crate | Role |
| --- | --- |
| `rv-core` | Connection models, address book, keysyms, prefs |
| `rv-session` | Tokio RFB session, framebuffer, VeNCrypt |
| `rv-app` | GPUI UI |

macOS is the primary target. Linux and Windows should compile via GPUI.

## License

[MIT](LICENSE) © 2026 Max Lv
