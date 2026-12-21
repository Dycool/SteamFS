<p align="center">
  <img src="assets/steamfs.svg" alt="SteamFS" width="128" height="128">
</p>

# SteamFS

> [!WARNING]
> **Work in progress — unfinished.** This is an experimental Windows x64 filesystem. Games can load slowly, fail to start or have missing content. Keep independent backups of saves. Avoid competitive play and anti-cheat protected sessions while testing.

**Browse your Steam library on a virtual drive and stream game data directly from Steam.** SteamFS hosts no game files. The Rust desktop app and CLI share the same reader and local write overlay.

- 🎮 **Virtual library** — open a game’s install folder in Explorer or use **Folder** in the library.
- ⚡ **Parallel reads** — fetch SteamPipe chunks on demand and predict upcoming reads in RAM.
- 📊 **Live dashboard** — see transfer speed, memory, prediction hits, latency and errors.
- 💾 **Local writes** — persist changes made in game folders without copying entire remote files.
- 🔐 **Steam Guard** — sign in by QR code, then mount your library when you want to play.
- 🖥️ **Windows tray** — close the dashboard while your drive stays mounted.

## 🚀 Quick start

1. Download the **SteamFS-windows-x64** artifact from a successful [Windows build](https://github.com/Dycool/SteamFS/actions/workflows/build.yml). GitHub requires sign-in for Actions downloads. Tagged previews appear under [Releases](https://github.com/Dycool/SteamFS/releases). Extract the single **SteamFS.exe** from the ZIP.
2. Run **SteamFS.exe**. If prompted, install [WinFsp](https://winfsp.dev/rel/) and click **Check again**. SteamFS loads the installed x64 runtime directly from the registered WinFsp folder. The Windows driver remains a separate prerequisite.
3. Click **Sign in with Steam**. Scan the private QR code with Steam Guard and approve the SteamFS sign-in. Signing in leaves the drive unmounted.
4. Choose **Not installed** (default) or **All games**. Open **Settings** to choose a free drive letter, RAM ceiling, transfer limit and cache priorities. Close running games first for **All games**. Click **Mount library**. Future mounts use your saved login.
5. Open **Library** and search by title or App ID. Click **Folder** to browse the game directly. Select the title to check its manifests and any restricted depots. Single-click for details. Double-click a title to preload small files and previously requested archive chunks into available RAM. Direct launches also start preloading. **Launch from S:** starts the chosen executable directly on your selected drive. Only unmodified Windows executables listed by Steam appear here. No Steam launch arguments are forwarded.
6. Open a game under `S:\SteamLibrary\steamapps\common\<installdir>` in Explorer. SteamFS uses Steam product information where available and falls back to the title and App ID. Games sharing an install directory share a folder. The first loaded file wins on path collisions.
7. Close games and open files before selecting **Unmount drive**. SteamFS waits for the process it started directly. A launcher may exit before the game it starts, so close those games separately. The temporary reader window is released. Local writes survive.

### Windows tray

- With **Minimize to tray** off, there is no tray icon. Minimize sends SteamFS to the taskbar and **X** quits. If a drive is mounted, SteamFS asks before unmounting and quitting.
- With **Minimize to tray** on, both minimize and **X** hide the dashboard and keep the drive mounted. Click the tray icon or launch SteamFS again to reopen it. The tray menu includes **Quit SteamFS**. Turning the option off while hidden restores the dashboard.
- **Start with Windows** is off by default. Enable it in Settings or the tray menu to run `SteamFS.exe --tray` at Windows sign-in. If the drive was mounted at shutdown, SteamFS tries to restore it using the saved login and drive settings. Unmounting clears this request. Selecting **All games** turns off Windows startup and disables both startup controls. Steam’s own startup settings are untouched. Turn it off before moving or deleting the executable.

### Steam account

All mounts require Steam authentication. If Steam rejects the saved login, SteamFS stops and offers a new sign-in. Steam determines which depots an account may read. Games with missing depots can still be incomplete. Existing local changes remain in their original profile folders.

If you revoke SteamFS access in Steam, SteamFS detects it when Steam reports the logout or rejects the next sign-in. It stops fetching game data and asks you to **Sign in again**. An open game may fail to read files. Close it so SteamFS can finish unmounting. SteamFS keeps existing local writes. After a temporary connection loss, try **Mount library** again once you are back online.

A saved login belongs to the Windows user and persists independently of the Steam desktop account. SteamFS protects its own account name and refresh token with Windows DPAPI in `%LOCALAPPDATA%\SteamFS\session.bin`. Programs running as that user may be able to decrypt it. **Forget** removes the local session. Revoke access separately in Steam if needed. SteamFS does not import the desktop client's login tokens.

## Browsing and drive size

SteamFS supplements the owned games list with standalone titles from Steam package licenses. Soundtracks appear under `SteamLibrary\steamapps\music`. Search for `soundtrack` in Library to find them. Items with empty indexes are labeled **No accessible files** and omitted from Explorer. SteamFS requests game information in batches and prepares directory listings before Windows sees the drive. The first mount can take longer while SteamFS builds the index. The dashboard shows indexing progress. Some titles have no accessible Windows depots and their folders can be empty.

- Windows **used space** represents the logical size of the mounted games. It starts with estimates from Steam and updates as SteamFS verifies each game's accessible manifests, removes overlapping paths and applies local changes. **Free space** reflects the local disk available for writes. Windows shows their sum as capacity.
- A compressed per-account directory index under `%LOCALAPPDATA%\SteamFS\metadata` stores file names, sizes, directory flags and manifest IDs. It contains no file contents, chunk tables, keys or tokens. SteamFS checks ownership and manifest versions on each mount, reuses partial listings for up to 24 hours if public versions match, and requests fresh authorization before accessing file data. An updated game replaces its old index. You can delete the metadata folder while unmounted to rebuild it.
- Opening a file for data or launching a game still requires the live manifest. Reads, predictions and launch preloading can download chunks. Explorer previews and antivirus software can trigger reads.

## How storage works

A small read can require a complete encrypted, compressed SteamPipe chunk. SteamFS shares in-flight requests, verifies decoded lengths, checksums and manifest chunk IDs, and copies only requested ranges. Automatic read prediction starts with nearby chunks, follows sequential streams or repeating strides and backs off on unrelated jumps. The RAM window adjusts to available memory, with a configurable ceiling from 32 MiB to 50% of physical RAM, rounded down to whole MiB. The default is the smaller of 8 GiB and that ceiling. This limit covers the reader's budget. Windows caching, paging, network buffers, the game and other process allocations are separate.

**Settings** includes a 16–64 transfer slider and an editable 16–512 transfer limit (default 32). More transfers can increase network contention and memory use. SteamFS reserves capacity for demand reads from files up to 256 KiB.

**Cache priority** defaults to high below 64 MiB, normal from 64 through 128 MiB and low above 128 MiB. Both boundaries are adjustable. SteamFS learns the first 90 seconds of reads per title, saving up to 320 KiB of ordered chunk IDs. Subsequent launches request matching chunks first and use spare capacity for high-priority files. Older demand reads leave RAM first across roughly 12-second groups. Within a group, priority and recency decide eviction. SteamFS clears the window once the last observed process on the mounted drive exits, after a short grace period for launchers and active transfers. [Cache policy and tests](docs/SMALL_FILE_CACHE.md) cover the details.

SteamFS checks available RAM and system commit every second. Low available memory must persist for three samples unless critically low. High commit alone does not trigger a cut. Under pressure it halves the active limit (32 MiB minimum) and targets at least half the current contents for eviction as reads finish. After 30 healthy samples, the cap rises gradually. Windows controls paging, so the app cannot guarantee zero pagefile writes.

SteamFS has no SSD download cache. The only installed-game comparison is an opt-in test. App writes under game folders go into a per-profile SQLite database in `%LOCALAPPDATA%\SteamFS\overlays`. Treat that directory as save data. Back it up while unmounted. A changed base manifest can prevent reuse of partial changes. SteamFS refuses to combine those changes with mismatched content.

### Current limits

- Automatic selection targets public-branch Windows x64 base depots and English content. DLC, shared depots, symlinks, launchers, DRM, anti-cheat, updates and Steam Cloud behavior are not guaranteed. A failed manifest lookup can be retried after three seconds.
- The write overlay supports byte ranges, create, append, truncate, file replacement, deletion, same-game directory moves, basic attributes and timestamps. Cross-game moves and per-file NTFS ACLs are unsupported.
- The Rust preview starts with empty RAM and no saved launch history. The old experimental profile replay and game-specific warmups are unavailable. Existing profile files are left untouched.
- The **60-second first launch** goal remains open. See [measurements and methodology](docs/RUST_BENCHMARKS.md) and [the concurrency explanation](docs/COLD_START_CONCURRENCY.md).

## Command line

Run `SteamFS.exe` without arguments for the dashboard. The same executable accepts CLI commands. Use `--help` for syntax and `--license` for the embedded license. In PowerShell, pipe output to `Out-Host` to wait for a long-running GUI executable. QR login requires a private terminal with direct output. Run one mount per process. Stop with Ctrl+C or run the unmount command in another terminal.

```powershell
.\SteamFS.exe login
.\SteamFS.exe library S: | Out-Host
.\SteamFS.exe unmount S:
.\SteamFS.exe logout
```

| Command | Behavior |
| --- | --- |
| `library S: --qr` | One-time sign-in without saving |
| `game 730 S:` | Single app under `S:\App [730]\Files`, using your SteamFS login |
| `mount 730 2347770 U:` | Single read-only depot at the root |
| `check-game 730 U:` or `check 730 2347770 U:` | Mount read-only, sample 4 KiB and unmount |

Single-game, depot and check commands use the saved login by default and accept `--qr` for a one-time sign-in. CLI environment options include `STEAMFS_LIBRARY_MODE` (`missing` by default, or `all`), `STEAMFS_RAM_MIB` (32 to half of physical RAM in MiB), `STEAMFS_TRANSFERS` (16–512, default 32), `STEAMFS_READ_MODE` (defaults to Auto, with explicit policy overrides for CLI benchmarks) and `STEAMFS_OVERLAY_ROOT` (alternate location for local writes).

## Build

Use stable x64 Rust for Windows MSVC, Visual Studio C++ Build Tools, a Windows SDK and LLVM with libclang. Set `LIBCLANG_PATH` to the directory containing `libclang.dll` if needed. WinFsp is required for mounts only. The build uses bundled bindings and produces the application icon from SVG.

```powershell
cargo test --locked --release
cargo build --locked --release --bins
.\target\release\steamfs.exe
```

With an authenticated library mounted, run `./tests/folders.ps1 -Drive S: -Passes 2` in PowerShell to time each game's immediate directory listing. Add `-Csv results.csv` for per-game counts, errors and timings. For a recursive size check, set `$env:STEAMFS_LIBRARY_ROOT = 'S:\'` and run `cargo test --release --test folders -- --ignored --nocapture`. These tests do not read game contents.

GitHub Actions runs formatting, Clippy, tests and a Windows build on pushes to main and pull requests. A pushed `v*` tag also publishes a prerelease ZIP and SHA-256 checksum. Builds are unsigned.

## Credits and license

SteamFS source is [MIT licensed](LICENSE). Third-party components retain their licenses, including [steamwire](https://github.com/ZoniBoy00/steamwire), [winfsp-rs](https://crates.io/crates/winfsp) and [egui](https://github.com/emilk/egui).

[WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://github.com/winfsp/winfsp)

SteamFS is an independent project. Steam and Counter-Strike are trademarks of Valve Corporation.

## Steam client and protected layout

The dashboard delegates CS2 to Steam, which chooses its registered copy or offers installation. This does not certify VAC compatibility on a streamed drive.

Run `SteamFS.exe preview 730 T:` with an unused letter. It reads the install directory from Steam product info and mounts the selected base depots under `T:\SteamLibrary\steamapps\common\<installdir>`. It opens no save database, exposes no local changes, and rejects writes including update staging. Stop with `SteamFS.exe unmount T:`.

The read-only preview does not create app manifests or register an installation. Steam can reject read-only libraries or require writable storage for discovery, verification and patches. The dashboard and `library S:` use the same paths with writable game overlays. The experimental `steam-library 730 T:` command mounts a single game with its own separate overlay.

Selecting the drive in Steam Storage lets Steam create its own library metadata under `S:\SteamLibrary`. After adding the drive in Steam Storage, remount the same letter. SteamFS checks Steam's library list, prepares game folders and generates eligible `steamapps/appmanifest_<id>.acf` records before exposing the drive. Wait for **Mounted** before starting Steam. If Steam was already running, exit and reopen it after mounting to rescan.

**Not installed** omits games installed on other Steam drives. **All games** lists the full catalog. On a registered drive it experimentally prefers streamed copies by opening matching local app manifests exclusively for reading. Steam may report unreadable local manifests. SteamFS leaves game files and library settings in place. Local-only games and games without a complete virtual installation remain on their original drives.

When **All games** needs exclusive access to local manifests, SteamFS asks the running Steam client to exit normally with `-shutdown`. It waits up to 30 seconds, then reopens Steam after mounting or unmounting so the client rescans the libraries. A client that was already closed stays closed. If a game is detected or Steam stays open, the requested drive change stops. SteamFS never force-quits Steam. Windows releases the manifest handles on unmount or process exit. If a matching manifest is busy or has an update pending, finish the operation or use **Not installed**.

Run `SteamFS.exe audit S: | Out-Host` to check catalog and depot access for local installs missing from S: without mounting another drive. Append app IDs (for example `audit S: 10 220 500`) to check specific titles and their shared folders. All games uses matching public depot IDs and versions from the local Steam manifest, including localized content and DLC, subject to Steam authorization. Hover over the game count in **Library** for a breakdown, or search for a registration status. If a tool such as an SDK or editor shares a game’s install directory, SteamFS places the tool in `SteamLibrary\steamapps\tools` for browsing and keeps the original game path for Steam. SteamFS skips other shared install folders, incomplete Windows base depot sets, and entries without matching build, directory or launch information (soundtracks need no executable). The SteamFS catalog can therefore be larger than Steam's installed list. Steam's changes to matching installation records are stored in the account's writable overlay. Detection alone does not establish launch, update or anti-cheat compatibility.
Use the SteamFS dashboard to browse the catalog. Keep native installs, updates and workshop downloads on a normal Steam drive. The virtual library reports available space on the drive backing local writes, normally C:. A larger free-space value does not imply Steam updates are supported.

For a live Windows save rotation test, run `tests\saves.ps1 -Files "S:\SteamLibrary\steamapps\common\<installdir>"` with an actual game path. It creates a random temporary directory and tests replacement with backup, attributes and a populated directory move.
