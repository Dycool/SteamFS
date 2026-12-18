<p align="center">
  <img src="assets/steamfs.svg" alt="SteamFS" width="128" height="128">
</p>

# SteamFS

> [!WARNING]
> **Work in progress — unfinished.** This is an experimental Windows x64 filesystem. Games can load slowly, fail to start or have missing content. Keep independent backups of saves. Avoid competitive play and anti-cheat protected sessions while testing.

**Browse your Steam library on a virtual drive and stream game data directly from Steam.** SteamFS hosts no game files. The Rust desktop app and CLI share the same reader and local write overlay.

- 🎮 **Virtual library** — open a game's `Files` folder to load its authorized Windows manifests.
- ⚡ **Parallel reads** — fetch SteamPipe chunks on demand and predict upcoming reads in RAM.
- 📊 **Live dashboard** — see transfer speed, memory, prediction hits, latency and errors.
- 💾 **Local writes** — persist changes made in game folders without copying entire remote files.
- 🔐 **Steam Guard** — sign in by QR code, then mount your library when you want to play.
- 🖥️ **Windows tray** — close the dashboard while your drive stays mounted.

## 🚀 Quick start

1. Download the **SteamFS-windows-x64** artifact from a successful [Windows build](https://github.com/Dycool/SteamFS/actions/workflows/build.yml). GitHub requires sign-in for Actions downloads. Tagged previews appear under [Releases](https://github.com/Dycool/SteamFS/releases). Extract the ZIP into a writable folder.
2. Run **SteamFS.exe**. If prompted, install [WinFsp](https://winfsp.dev/rel/) and click **Check again**. SteamFS checks for the registered driver and copies the installed x64 runtime next to the executable on first mount.
3. Click **Sign in with Steam**. Scan the private QR code with Steam Guard and approve the SteamFS sign-in. Signing in leaves the drive unmounted.
4. Choose a free drive letter, RAM ceiling and read predictor. Click **Mount library**. Future mounts use your saved login.
5. Open **Library** and search by title or App ID. Select a game to check its manifests and any restricted depots. Selecting a game does not pre-download its files. **Launch from S:** starts the chosen executable directly on your selected drive. Only unmodified Windows executables listed by Steam appear here. No Steam launch arguments are forwarded.
6. You can also use **Open in Explorer** to launch a compatible executable inside `S:\Title [AppID]\Files\`. The separate **Play via Steam** shortcut sends the ID to the desktop Steam client. Steam can choose an installed copy or prompt to install. SteamFS does not register games as installed.
7. Close games and open files before selecting **Unmount drive**. SteamFS waits for the process it started directly. A launcher may exit before the game it starts, so close those games separately. The temporary reader window is released. Local writes survive.

### Windows tray

Close the dashboard with **X** to keep SteamFS and the mounted drive running. Click the tray icon or launch SteamFS again to reopen the dashboard. Right-click the icon for drive status, sign-in, mounting, the game library, Explorer and **Quit SteamFS**. Quitting with a mounted drive asks you to confirm unmounting. If the tray is unavailable, keep the dashboard open.

- **Minimize to tray** makes the minimize button hide the window too. By default it minimizes to the taskbar.
- **Start with Windows** is off by default. It runs `SteamFS.exe --tray` at Windows sign-in for the current user, without signing in to Steam or mounting a drive. Turn it off before moving or deleting the executable.

### Steam account

All mounts require Steam authentication. If Steam rejects the saved login, SteamFS stops and offers a new sign-in. Steam determines which depots an account may read. Games with missing depots can still be incomplete. Existing local changes remain in their original profile folders.

If you revoke SteamFS access in Steam, SteamFS detects it when Steam reports the logout or rejects the next sign-in. It stops fetching game data and asks you to **Sign in again**. An open game may fail to read files. Close it so SteamFS can finish unmounting. SteamFS keeps existing local writes. After a temporary connection loss, try **Mount library** again once you are back online.

A saved login belongs to the Windows user and persists independently of the Steam desktop account. SteamFS protects its own account name and refresh token with Windows DPAPI in `%LOCALAPPDATA%\SteamFS\session.bin`. Programs running as that user may be able to decrypt it. **Forget** removes the local session. Revoke access separately in Steam if needed. SteamFS does not import the desktop client's login tokens.

## How storage works

A small read can require a complete encrypted, compressed SteamPipe chunk. SteamFS shares in-flight requests, verifies decoded lengths, checksums and manifest chunk IDs, and copies only requested ranges. The default predictor looks one chunk ahead. **On demand only** turns off speculative reads. The RAM window adjusts to available memory, with a configurable ceiling from 32 MiB to 8 GiB. This limit covers the reader's budget. Windows caching, paging, network buffers, the game and other process allocations are separate.

SteamFS has no SSD download cache. The only installed-game comparison is an opt-in test. App writes under `Files` go into a per-profile SQLite database in `%LOCALAPPDATA%\SteamFS\overlays`. Treat that directory as save data. Back it up while unmounted. A changed base manifest can prevent reuse of partial changes. SteamFS refuses to combine those changes with mismatched content.

### Current limits

- Automatic selection targets public-branch Windows x64 base depots and English content. DLC, shared depots, symlinks, launchers, DRM, anti-cheat, updates and Steam Cloud behavior are not guaranteed. A failed manifest lookup can be retried after three seconds.
- The write overlay supports byte ranges, create, append, truncate, file replacement, deletion and empty directory operations. Cross-game moves, moving populated directories and full NTFS security semantics are unsupported.
- The Rust preview starts with empty RAM and no saved launch history. The old experimental profile replay and game-specific warmups are unavailable. Existing profile files are left untouched.
- The **60-second first launch** goal remains open. See [measurements and methodology](docs/RUST_BENCHMARKS.md) and [the concurrency explanation](docs/COLD_START_CONCURRENCY.md).

## Command line

Use `steamfs-cli.exe` for terminal output. Run one mount per process. Stop with Ctrl+C or run the unmount command in another terminal.

```powershell
.\steamfs-cli.exe login
.\steamfs-cli.exe library S:
.\steamfs-cli.exe unmount S:
.\steamfs-cli.exe logout
```

| Command | Behavior |
| --- | --- |
| `library S: --qr` | One-time sign-in without saving |
| `game 730 S:` | Single app under `S:\App [730]\Files`, using your SteamFS login |
| `mount 730 2347770 U:` | Single read-only depot at the root |
| `check-game 730 U:` or `check 730 2347770 U:` | Mount read-only, sample 4 KiB and unmount |

Single-game, depot and check commands use the saved login by default and accept `--qr` for a one-time sign-in. CLI environment options include `STEAMFS_RAM_MIB` (32–8192), `STEAMFS_TRANSFERS` (2–16), `STEAMFS_READ_MODE` (NextChunk, MultiStream, Adaptive, Demand, Scan, Leap, Tap, Juice or Fixed) and `STEAMFS_OVERLAY_ROOT` (alternate location for local writes).

## Build

Use stable x64 Rust for Windows MSVC, Visual Studio C++ Build Tools, a Windows SDK and LLVM with libclang. Set `LIBCLANG_PATH` to the directory containing `libclang.dll` if needed. WinFsp is required for mounts only. The build uses bundled bindings and produces the application icon from SVG.

```powershell
cargo test --locked --release
cargo build --locked --release --bins
.\target\release\steamfs.exe
```

GitHub Actions runs formatting, Clippy, tests and a Windows build on pushes to main and pull requests. A pushed `v*` tag also publishes a prerelease ZIP and SHA-256 checksum. Builds are unsigned.

## Credits and license

SteamFS source is [MIT licensed](LICENSE). Third-party components retain their licenses, including [steamwire](https://github.com/ZoniBoy00/steamwire), [winfsp-rs](https://crates.io/crates/winfsp) and [egui](https://github.com/emilk/egui).

[WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://github.com/winfsp/winfsp)

SteamFS is an independent project. Steam and Counter-Strike are trademarks of Valve Corporation.
