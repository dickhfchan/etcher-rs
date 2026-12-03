# etcher-rs

A Rust rebuild of [balenaEtcher](https://github.com/balena-io/etcher): flash OS images to SD cards and USB drives, safely.

**Status: phase 4. The desktop app (Tauri), CLI and `etcher-helper` (a drop-in for Etcher's privileged Node sidecar) work on macOS. On Linux, the CLI and the desktop app have flashed a USB stick end to end (Ubuntu, GNOME); wider testing is still needed. Windows is not supported yet.**

**Download:** Linux installers (`.deb`, `.rpm`, `.AppImage`) are on the [Releases](https://github.com/dickhfchan/etcher-rs/releases) page.

**Install on Linux (x86_64)** with one command. It picks the `.deb`, `.rpm` or `.AppImage` for your distro and checks it against the release's `SHA256SUMS`:

```sh
curl -fsSL https://raw.githubusercontent.com/dickhfchan/etcher-rs/main/scripts/install.sh | sh
```

Add `-s -- --appimage` to force the AppImage, `-s -- --version v0.1.0` for a specific release, or `-s -- --dry-run` to see what it would download.

## Layout

| Crate | What it does | Etcher equivalent |
|---|---|---|
| `crates/etcher-core` | image sources (file or HTTP(S)) and decompression (gz, bz2, xz, zstd, zip), MBR/GPT parsing, safety checks, a writer that handles several targets at once, read-back verify | `etcher-sdk`, `lib/shared/drive-constraints.ts`, `lib/util/child-writer.ts` |
| `crates/etcher-drives` | drive listing, unmount, eject (macOS: `diskutil -plist`; Linux: `lsblk --json`) | `drivelist` |
| `crates/etcher-cli` | the `etcher` binary | — |
| `crates/etcher-helper` | the privileged flashing process; speaks Etcher's WebSocket protocol | `lib/util/api.ts`, `child-writer.ts`, `scanner.ts`, `source-metadata.ts` |
| `crates/etcher-gui` | Tauri v2 desktop app: plain HTML/CSS/JS frontend (no npm), Rust backend | `lib/gui/` (Electron + React) |
| `crates/etcher-client` | GUI side of that protocol: spawn the helper (with a password prompt if needed), connect, heartbeats | `lib/gui/app/modules/api.ts`, `lib/shared/sudo/*` |

## Usage

```sh
cargo build --release
./target/release/etcher list            # removable drives (add --all for system/virtual ones, --json for JSON)
./target/release/etcher info os.img.xz  # compression, size, partition table
sudo ./target/release/etcher flash os.img.xz disk4              # or /dev/sdb on Linux
sudo ./target/release/etcher flash os.img.xz disk4 disk5 disk6  # several drives at once
sudo ./target/release/etcher flash https://example.com/os.img.xz disk4   # stream from a URL
./target/release/etcher flash os.img.xz out.img                 # write to a file instead
```

`flash` options: `--yes` (skip the prompt), `--no-verify`, `--no-eject`, `--allow-system`, `--allow-large`.

## Desktop app

```sh
cargo build --workspace          # builds etcher-gui and etcher-helper side by side
./target/debug/etcher-gui
```

Like Etcher: pick an image (file, URL, or drag-and-drop), pick one or more targets, then Flash. You get the password prompt, then progress with Cancel and Skip, then a result for each drive.

Unlike Etcher, the GUI doesn't start a helper just to list drives or inspect images; those don't need root, so it does them itself. Only the write runs in a root `etcher-helper`, started with a random token.

The drive picker uses the same safety checks as the CLI:
- system and virtual drives are hidden unless you ask to see them;
- drives that are too small, read-only, or hold the image can't be selected;
- system drives and drives over 128 GB need a second confirmation.

Closing the window mid-flash asks before cancelling.

Environment variables for development:
- `ETCHER_RS_NO_ELEVATE=1`: run the helper as the current user. That's enough for drives you own, such as macOS RAM disks from `hdiutil attach -nomount ram://131072`.
- `ETCHER_RS_AUTOTEST="<image>|<disk>[,<disk>]"`: the UI selects the image and drives and presses Flash by itself.
- `ETCHER_RS_HELPER=/path/to/etcher-helper`: use a helper from somewhere else.

`crates/etcher-gui/preview/run.sh` renders the UI states offscreen with a fake backend, saving PNGs to `preview/out/`. This is handy because screen capture usually needs extra permissions.

The name "Etcher" and its logo belong to balena, so pick your own branding before distributing.

## Packaging

```sh
cargo install tauri-cli --version "^2" --locked   # once
scripts/package.sh                                # installers for this machine
```

Output goes to `target/<triple>/release/bundle/`:

| Platform | Bundles | Notes |
|---|---|---|
| macOS (built and tested) | `macos/etcher-rs.app` (15 MB), `dmg/etcher-rs_<ver>_<arch>.dmg` (7 MB) | `etcher-helper` sits next to the GUI in `Contents/MacOS/`. Ad-hoc signed |
| Linux (built in CI on Ubuntu 22.04) | `.deb`, `.rpm`, `.AppImage` | The packages depend on polkit for `pkexec` |

- `etcher-helper` is bundled as a Tauri sidecar (`bundle.externalBin`). Tauri needs that file to exist at build time, so the sidecar setting is kept in `crates/etcher-gui/tauri.bundle.conf.json`, which only `package.sh` uses. Plain `cargo build` doesn't need it.
- **macOS signing:** the app is only ad-hoc signed. On another Mac, Gatekeeper will refuse to open a downloaded copy until it's right-clicked → Open, or until you run `xattr -dr com.apple.quarantine etcher-rs.app`. For real distribution, set `bundle.macOS.signingIdentity` to your Developer ID certificate and export `APPLE_ID`, `APPLE_PASSWORD` and `APPLE_TEAM_ID`; Tauri then signs with your identity and notarizes.
- **CI:** `.github/workflows/build.yml` tests and packages on macOS (Apple Silicon and Intel) and Ubuntu 22.04, and uploads the installers as build artifacts. Pushing a `v*` tag (e.g. `git tag v0.1.0 && git push origin v0.1.0`) also publishes the Linux installers and a `SHA256SUMS` file as a GitHub Release; versions below 1.0.0 and tags with a suffix are marked as pre-releases. Keep the tag in step with `version` in `Cargo.toml` and `crates/etcher-gui/tauri.conf.json`.

## etcher-helper

It works like Etcher's sidecar:
- The GUI starts it, with a password prompt when it needs to write to drives.
- It listens on `ws://127.0.0.1:<port>` and exchanges JSON messages shaped `{"type", "payload"}`.
- It exits after one job, or when heartbeats stop.

| GUI → helper | helper → GUI |
|---|---|
| `ready`, `heartbeat`, `scan`, `sourceMetadata` (JSON string), `write` (`{image, destinations, SourceType, autoBlockmapping, decompressFirst}`), `cancel`, `skip`, `terminate` | `ready`, `log`, `drives` (JSON string of drivelist-shaped drives), `sourceMetadata` (JSON string), `state` (etcher-sdk `MultiDestinationProgress`: `type`, `percentage`, `speed`, `eta`, `active`, `failed`, …), `fail` (`{device, error}`), `done` (`{results: {bytesWritten, devices: {failed, successful}, errors}}`), `abort`, `skip` |

It reads the same environment variables as Etcher's sidecar: `ETCHER_SERVER_ADDRESS`, `ETCHER_SERVER_PORT` and `ETCHER_TERMINATE_TIMEOUT`. They can also be passed as `--KEY=value` arguments.

Safety additions (Etcher's sidecar runs as root behind an unauthenticated socket):
- **Loopback only:** it won't listen on any other address.
- **No web pages:** a browser `Origin` that isn't local (e.g. `https://evil.example`) is rejected. WebSockets aren't covered by CORS, so without this any website could drive the root helper.
- **One client only.** With `ETCHER_RS_TOKEN` set, the client must also connect to `/<token>`; `etcher-client` generates a random one.
- **Destinations are checked against its own drive list.** The client's `raw` path is never trusted. Drives that are read-only or hold the image are refused. Regular files are only accepted when the helper is *not* running as root.
- **macOS root rights use `sudo -A`, not `osascript … with administrator privileges`.** A helper started through `osascript` isn't attributed to the app by macOS privacy controls (TCC), so even as root it gets "Operation not permitted" reading images in `~/Downloads`, `~/Desktop` or `~/Documents`.
- **On drives, verification reads through the same handle that wrote**, as etcher-sdk does. Closing a raw disk after writing a new partition table makes macOS re-scan it, which can invalidate a freshly reopened handle.
- **`skip` doesn't cut writes short:** it ends verification cleanly instead of killing the process.

Not supported yet: `autoBlockmapping`, `decompressFirst` (it logs this and streams), and Raspberry Pi USB boot devices in `scan`.

Try the whole GUI flow from a terminal (scan with an unprivileged helper on :3434, then write with a privileged one on :3435):

```sh
cargo build --workspace --examples
./target/debug/examples/gui_sim --privileged os.img.xz disk4   # macOS password dialog / Linux polkit prompt
```

## Safety rules

- The target must be a **whole drive** from the drive list. Partitions (`disk4s1`, `sdb1`) and unknown `/dev` paths are refused.
- **Refused:** drives that are read-only, too small for the image, or that hold the image file. Same rules as Etcher.
- **System drives** are refused unless you pass `--allow-system`.
- **Drives over 128 GB** always need the drive name typed in, even with `--yes`, unless you pass `--allow-large`.
- Without a terminal and without `--yes`, nothing is written.

## How writing works

```text
                ┌── bounded queue ──▶ writer thread ──▶ /dev/rdisk4
 source ──▶ reader thread ──────────▶ writer thread ──▶ /dev/rdisk5
  (download,     └── bounded queue ──▶ writer thread ──▶ out.img
   decompress, hash)
```

- Each chunk is decompressed once and shared by all writers. Chunks come from a fixed pool (at most 64 × 4 MiB), so memory use is capped and the slowest drive sets the pace.
- A drive that fails (unplugged, too small, I/O error) drops out and the others carry on. `etcher` exits 1 if any target failed, and only ejects drives that succeeded.
- `Control::skip_verify` ends verification early (Etcher's "Skip" button). The CLI doesn't expose it yet; it's for the GUI.
- **URLs:** the download is streamed and never seeked, so zips are read entry by entry and the first `.img`/`.iso`/… entry is used. Sizes are often unknown until the download finishes, so the "too small" check falls back to the download size.

- macOS writes through `/dev/rdiskN` with `F_NOCACHE`. Linux uses `O_DIRECT | O_EXCL` with 4 KiB-aligned buffers.
- The last chunk is zero-padded to a whole sector. Device capacity is checked before each write, because macOS raw devices return EINVAL rather than ENOSPC past the end.
- An xxh3 checksum is taken while writing. Verify reads the drive back with the cache bypassed and compares checksums.
- Ctrl-C cancels between chunks.

## Testing

`cargo test` runs:
- unit tests: partition parsing, safety checks, lsblk/diskutil parsing helpers
- end-to-end tests that flash every compression format to a file, from disk and from a local HTTP server (with and without Content-Length)
- `etcher-helper`: 11 protocol tests that drive the real binary over WebSocket like Etcher's GUI does: metadata, writing two targets, a client posing as a USB stick with `/dev/null`, cancel, skip, scan, heartbeat timeout, web-page origin, second client, token, final progress message
- several targets at once; a target failing at the start or halfway (a FIFO that hangs up) while the rest finish, with only 2 buffers so a leaked buffer would deadlock; cancel; skip-verify

To test against a real raw device on macOS without risking a real disk, use a RAM disk:

```sh
DEV=$(hdiutil attach -nomount ram://131072 | awk '{print $1}')   # 64 MB, owned by you, no sudo needed
./target/debug/etcher flash test.img.xz ${DEV#/dev/} --yes
```

## Roadmap

1. ✅ CLI MVP (single target, verify, safety checks)
2. ✅ Several targets at once, HTTP(S) sources
3. ✅ `etcher-helper` (protocol-compatible with Etcher's sidecar) and `etcher-client`, with root rights via `sudo -A` + a password dialog (macOS) / `pkexec` (Linux)
4. ✅ Tauri v2 GUI
5. ✅ Packaging (macOS `.app`/`.dmg`; Linux `.deb`/`.rpm`/AppImage via CI)
6. Windows (`\\.\PhysicalDriveN`, lock and dismount volumes), dmg, skipping empty ext space, Raspberry Pi USB boot
