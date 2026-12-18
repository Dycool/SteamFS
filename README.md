# SteamFS

SteamFS presents your Steam library as a Windows drive. Your PC streams authorized game data directly from Steam's content servers into a temporary RAM window. SteamFS hosts no game files. Changes made inside a game's `Files` folder persist locally.

**Experimental.** Account library mounting and direct launch of Counter-Strike 2 into a local Mirage session have been tested. Cold loads can take several minutes. Back up important saves.

## Try it

Use Windows x64, the [.NET 8 SDK](https://dotnet.microsoft.com/download/dotnet/8.0), and [WinFsp](https://winfsp.dev/rel/) (tested with 2.2). The build uses the installed `winfsp-msil.dll`. For a custom installation, set the `WinFspPath` environment variable to its containing directory.

### Optional x64 LZMA decoder

For games with VZip chunks, build the native decoder before building SteamFS. From the repository root in an **x64 Native Tools Command Prompt for VS 2022**, with the C++ workload and 7-Zip installed, run

```bat
powershell -NoProfile -File native\build.ps1
dotnet build -c Release
dotnet run -c Release --no-build -- library S:
```

The script verifies the SHA-256 of the [7-Zip LZMA SDK 26.06](https://www.7-zip.org/sdk.html), then builds its C and x64 assembly decoder locally. Use `-Archive` for an existing SDK archive or `-SevenZip` to specify the extractor. The .NET build copies `native/bin/SteamFS.Lzma.dll` beside the app if present. With no DLL in the application folder, SteamKit handles all decoding. The decoder uses the existing output buffer as its dictionary. SteamFS checks frame length, Adler-32 and the manifest chunk ID before releasing native results. Other formats still use SteamKit. The mount log counts successful native decodes under `x64 LZMA`.

### Mount your library

From the repository root, pick a free drive letter and run

```powershell
dotnet run -- library S:
```

Open the drive in Explorer. Without a saved session, SteamFS uses the running Steam profile's library cache filenames and local Steam installation records. It requests public title metadata from Steam in batches and mounts folders named `Title [AppID]`. No separate account sign-in is needed. The list can include stale entries, demos and other installed titles, and miss games without local metadata. It is not proof of ownership.

### Remember a SteamFS sign-in

Run `dotnet run -- login` in a private terminal, scan the QR code in Steam Guard and approve the SteamFS sign-in. Future `library` mounts reuse this account until Steam expires or revokes the session. Remount any existing drive to switch accounts. Repeat `login` to renew or replace the session.

SteamFS saves only the account name and refresh token in `%LOCALAPPDATA%\SteamFS\session.bin`, encrypted with [Windows DPAPI](https://learn.microsoft.com/en-us/dotnet/api/system.security.cryptography.protecteddata) for the current Windows user. Other programs running as that user may decrypt it. Use this only on a trusted Windows profile. The saved account remains selected even if the desktop Steam account changes. Run `dotnet run -- logout` to remove the local session and unmount active drives to close existing connections. Local deletion does not revoke a token at Steam.

For a single sign-in without saving or replacing a session, use `dotnet run -- library S: --qr`. Account mode requests played free games and family licenses too. SteamFS does not read the Steam client's saved authentication tokens. In either mode, automatic selection skips depots for which Steam denies access, so the resulting game folder may be incomplete.

| Inside each game | What happens |
| --- | --- |
| `Files` | Browse the merged Windows depots. For a compatible game, try opening its executable here to run from the virtual drive. |
| `Play via Steam.url` | Sends the app ID to the installed Steam client. Steam can prompt for a normal installation, since SteamFS does not register virtual installations. Cancel that prompt to avoid a download. |

Listing titles and reading shortcuts do not load depot manifests. The first request inside a game's `Files` folder resolves its depots. Windows or other programs can trigger those requests too. The drive reports the combined allocation of resolved content. Metadata for opened titles stays in memory until unmount. If one title fails, its shortcut and other games remain available. Remount to retry.

Automatic selection covers directly listed, public-branch Windows x64 and platform-neutral base depots, with English or neutral language. Later depots override earlier files per [Steam's mount order](https://partner.steamgames.com/doc/store/application/depots). Shared depots from other apps, DLC, 32-bit-only depots, low-violence variants and other languages are outside automatic selection. Some games will have missing files.

### Test without a personal account

Run the anonymous check against [TF2 dedicated server assets](https://steamdb.info/app/232250/depots/).

```powershell
dotnet build
dotnet run --no-build -- check-game 232250 S:
```

The check mounts the drive, enumerates its root, samples the largest file, compares against a separate CDN request and a memory-mapped view, hashes a small file if available, then unmounts. It never starts a program from the depot.

To keep the drive mounted for Explorer or other applications, run

```powershell
dotnet run --no-build -- game 232250 S:
```

Close open files and press **Ctrl+C** in that terminal or run `dotnet run -- unmount S:` from another terminal. An occupied letter is rejected. SteamFS leaves existing Steam libraries and installation records alone.

```text
SteamFS login | logout
SteamFS library <drive:> [--qr] [--profiles|--prepare=<app-id>]
SteamFS unmount <drive:>
SteamFS game <app-id> <drive:> [--qr] [--profiles]
SteamFS check-game <app-id> <drive:> [--qr]
SteamFS <mount|check> <app-id> <depot-id> <drive:> [--qr]
```

- `game` and `check-game` show a single app using the library layout. `mount` and `check` put a single depot at the drive root. These commands default to anonymous access. Another test pair is `1007 1004` for the [Windows Steamworks redistributables](https://steamdb.info/app/1007/depots/).
- For a depot licensed to your own account, append `--qr` in a private, interactive terminal. Scan the challenge in Steam Guard and review the sign-in request. SteamFS asks for a nonpersistent session and saves no credentials or tokens in this mode.
- Only the current public branch of a directly listed depot is supported. A free store listing does not necessarily grant anonymous download access. Steam must issue a depot key and authorize the manifest. Use only content you have permission to access. Review the [Steam Subscriber Agreement](https://store.steampowered.com/subscriber_agreement/), including third-party software and automation restrictions, and any game-specific terms. This project has no Valve endorsement.

## Learn launch reads

Profiles are opt-in. Mount, start a game from its `Files` folder, reach the desired menu or map, close the game and unmount cleanly.

```powershell
dotnet run -c Release -- library S: --profiles
```

The next mount with `--profiles` uses that order to fetch likely chunks in parallel from Steam. A single executable icon probe does not trigger replay. The reader starts after observing at least four distinct chunks and a second file with different contents. It can run up to 3 GiB ahead, bounded by half the current buffer budget. Incorrect predictions consume bandwidth and can be evicted. Reads always use the selected manifests and local changes.

To begin downloading a known game's launch data as soon as the drive mounts, specify its app ID. This also enables profiles. For CS2, run

```powershell
dotnet run -c Release -- library S: --prepare=730
```

Preparation can fill up to three quarters of the current RAM budget. You can start playing while it runs. The preparation time counts toward the total time from mount to play. On a new build with no matching profile, launch normally to train it.

Each app has one local profile per SteamFS account or anonymous session group in `%LOCALAPPDATA%\SteamFS\profiles\<SteamID or anonymous>\<AppID>.launch`. The first five minutes after the first executable read can record up to 16,384 unique chunk references. Each contains a manifest file hash and a chunk number. Prefetches do not train the profile. Other programs reading the same game during this period can influence the result. The profile contains a fingerprint of the ordered depot versions, so an update invalidates it. It contains no game bytes, login data or command line. To forget a profile, unmount and delete its `.launch` file. Saves are separate.

## Local writes

The `library` and `game` commands enable writes under each game's `Files` folder. `check`, `check-game` and single-depot `mount` remain read-only.

SteamFS keeps an SQLite database in `%LOCALAPPDATA%\SteamFS\overlays\<SteamID>\changes.db`. Anonymous sessions share the `anonymous` profile on the current Windows account. Each profile allows one writable mount at a time. All programs with write access to the mount can make persistent changes, including changes to executable files.

* Each write stores just the bytes written, indexed by game, file and offset. Untouched ranges come from Steam. Truncation followed by extension reads back zeros. A program that rewrites an entire file will store that entire file locally.
* File replacement, rename and deletion use SQLite transactions with write-ahead logging and full synchronization. A partially edited file depends on its original manifest hash. If the base changes, SteamFS refuses to load the affected game and preserves the edits. Automatic migration is currently unavailable.
* For a backup, close games, unmount and copy the whole profile directory, including any journal files. Logout leaves local edits in place. The database is local to this PC and separate from Steam Cloud.
* Directory renames, alternate data streams and full NTFS metadata support are outside the current implementation. A crash can lose changes still buffered by an application or Windows.

## What a 4 KiB read costs

[SteamPipe](https://partner.steamgames.com/doc/sdk/uploading) divides file content into independently compressed and encrypted chunks, commonly around 1 MiB. A read inside one chunk requires that chunk. A read straddling a boundary requires both. CDN traffic depends on compression and the requests Windows actually sends to WinFsp.

1. SteamFS resolves up to four depots at once, preserving the original mount order. `SteamDepot` uses SteamKit2 to pin a manifest for the lifetime of the drive. It reuses an HTTPS CDN client and distributes overlapping requests across up to four eligible Steam hosts. The selector weighs in-flight work and recent chunk times within this mount. No separate probe requests are sent. Transient errors get up to three attempts. Remount to refresh the manifest or recover a lost session.
2. `DepotVolume` builds a case-insensitive directory tree with 64-bit sizes. Enumeration and metadata queries require no asset data. Links, conflicting paths and unsupported chunk layouts fail at mount time. Timestamps use the manifest creation time.
3. `ChunkReader` binary searches the sorted offsets, shares simultaneous requests for the same manifest chunk, and copies just the intersecting bytes into the WinFsp buffer. Both decoder paths check decompressed length and Adler-32. Reads stop at EOF.
4. Up to 16 parallel transfers share a decoded buffer budget including active downloads. Every three seconds SteamFS checks available physical memory plus the buffers it can reclaim. It targets 80% of the amount above 4 GiB, bounded between 32 MiB and 8 GiB. It allocates buffers on demand, preferentially evicts unused predictions and cuts the target further when Windows reports under 2 GiB available. Active requests can finish as the budget shrinks. Eviction and unmount clear the buffers. SteamFS writes no downloaded asset cache to disk.

### Parallel reads

See [Why cold launches leave bandwidth unused](docs/COLD_START_CONCURRENCY.md) for a worked example, measured concurrency and the 60-second launch target.
The [predictive read engine research notes](docs/PREDICTIVE_READ_ENGINES.md) compare OpenZFS, TaP, Leap, JuiceFS and libCacheSim and outline first-launch experiments.

The default reader learns from live requests without using game names, executable formats or saved history. It recognizes scans and repeating byte strides, resolves predictions against actual manifest boundaries, and shortens its window after a seek. Demand misses go to the front of the scheduler. When the game asks for a prediction in progress, SteamFS shares the transfer. Queued predictions can be promoted or dropped. Speculation leaves up to two transfer slots available for demand.

The log groups elapsed time with outstanding demand by the number of unique chunks pending (one, two to three, or four and above). It counts a shared transfer once and includes queue time. This helps distinguish a shallow request stream from a saturated scheduler.

The initial limit is 12 simultaneous transfers. The scheduler samples completion rate and transfer time including decoding under load, then adjusts up to 16. Errors and low memory reduce the limit. The RAM accounting includes a scratch estimate for encrypted and decrypted input alongside in-flight decoded data.

Set these optional process environment variables before starting SteamFS. Remount to change them.

| Variable | Values |
| --- | --- |
| `STEAMFS_READ_MODE` | `Demand` disables reader speculation and profiles. `Fixed` looks four chunks ahead on sequential reads. `Sequential` adapts its distance. `Adaptive` adds strides and is the default. `Correlated` also tries up to three recurring transitions across files in the current mount. `Legacy` selects the older scan rules, executable imports and CS2 icon hints. |
| `STEAMFS_TRANSFERS` | Set a fixed limit from 2 to 16 to disable automatic adjustment. |
| `STEAMFS_RAM_MIB` | Set a ceiling from 32 to 8192 MiB. The reader can shrink further under memory pressure. |
| `STEAMFS_WINDOWS_CACHE` | Set to `0` to compare against the original Windows I/O path. |

SteamFS enables [WinFsp cached reads](https://github.com/winfsp/winfsp/blob/master/src/sys/create.c) so Windows can overlap reads to a single file. Writable mounts use this path only with the supported WinFsp 2.2 x64 ABI. New files, write handles and overlay files bypass the Windows cache through the [per-handle DisableCache flag](https://github.com/winfsp/winfsp/blob/master/inc/winfsp/fsctl.h). A previously opened read handle can trigger a whole-page flush on truncation. SteamFS skips a redundant writeback only when it can verify the entire range against current local edits, zero extensions and resident base bytes. Otherwise Windows-supplied bytes are persisted for correctness. This comparison never downloads additional data.

That buffer bound covers only SteamFS's mount reader. The manifest, file tree, runtime, SteamKit's pooled buffers, decompression workspace and Windows file cache also use memory. The diagnostic check uses a separate reference chunk. [Windows caching](https://learn.microsoft.com/en-us/windows/win32/fileio/file-caching), paging, memory mapping and other processes can cause additional I/O. There is no guarantee of zero physical disk writes.

The mount reports cumulative counters every five seconds. CDN payload includes successful prefetches. Distinct requested size counts the compressed length of each requested manifest chunk once, including startup metadata reads. Repeat size counts successful re-downloads. Fetch time sums overlapping transfers, so it can exceed elapsed time. All counters reset on remount.

Read, demand queue and transfer p50/p95/p99 times are approximate upper bucket edges in milliseconds. Queue wait covers new demand transfers and queued promotions up to admission. Read time starts inside the reader, excluding earlier Windows waits. A useful prediction includes cases where a demand joined a speculative download before it finished. Unused bytes include completed predictions still awaiting use and wasted predictions already evicted. See [parallel benchmarks](docs/PARALLEL_READS.md) for application-side timings.

## Measured results

A Windows run on 17 December 2026 used `check 232250 232250 S:` with TF2 server assets manifest `8560074840587075780`. These are single-run observations.

| Operation | Observed result |
| --- | ---: |
| Mounted logical size | 14,295,649,453 bytes |
| Root listing | 0 content reads |
| Open `tf\maps\pl_embargo.bsp` (144,109,617 bytes) | 147 ms, 2 filesystem reads |
| 4,096 bytes at offset 72,660,790 | 68 ms, matched direct CDN and mapped view |
| Small file SHA-1 | Matched manifest |
| Total returned by WinFsp during check | 196,679 bytes across 6 reads |
| Successful chunk payloads including independent verification | 4,323,456 compressed bytes across 7 requests |
| Peak process working set | 82.5 MiB |
| Files left in initially empty working directory | 0 |

Payload counts use manifest compressed lengths and exclude metadata, protocol overhead and failed requests. The directory check does not measure OS-wide disk activity. Results vary with network conditions and background readers. In a separate TF2 Windows binaries test (`232250 232255`), a DLL sample and hash check triggered 71 filesystem reads and 18,628,704 compressed bytes. Applications that scan or preload assets can demand entire files. Repeated small reads may be slow or consume more bandwidth than an installation.

The separate `check-game 232250 S:` test resolved both the common assets (232250) and Windows binaries (232255). It listed seven entries under `Files` before any chunk downloads and passed the range, mapping and hash checks.

## Compare with an installed copy of Counter-Strike 2

With CS2 closed and up to date, use an unused drive letter. This opt-in integration test needs network access and a local CS2 installation.

```powershell
dotnet run --project tests -- cs2 S:
```

The test finds `appmanifest_730.acf` via Steam's library list. You can also supply its path after the drive letter. It checks the installed content depot against the live public manifest, mounts that depot anonymously, and opens both sets of files read-only. A different manifest, an update during the run, a missing file, or any mismatch fails the test. It never launches CS2.

Each of four archives gets six checks at identical offsets on both drives. Three 4 KiB reads sample the header, a chunk interior and the boundary between two actual SteamPipe chunks. The test also maps 64 KiB, requests 4 KiB with only 137 bytes remaining and reads exactly at EOF.

The extended comparison adds 96 seeded 4 KiB reads in Dust II, a 64 MiB sequential comparison and a byte comparison of numbered archive ranges listed under `panorama/images/icons/` in the CS2 VPK directory. The repeat group targets different offsets within the parallel group's chunks. Windows caching can affect all three groups. The local installation is used only as a test reference.

On 17 December 2026, build `27459479`, content depot `2347770`, manifest `2937179926468589707` matched the local installation. **All 24 checks passed** across `game/csgo/pak01_000.vpk`, `game/csgo/pak01_dir.vpk`, `game/csgo/maps/de_dust2.vpk` and `game/core/pak01_000.vpk`.

| One run | Installed CS2 | SteamFS |
| --- | ---: | ---: |
| Four file opens | 35.419 ms | 560.595 ms |
| 24 checks, excluding opens | 5.288 ms | 1,575.058 ms |
| Dust II 4 KiB across a chunk boundary | 0.160 ms | 81.088 ms |
| Bytes compared | 311,844 | 311,844 |

WinFsp served 1,089,265 bytes in 32 requests. SteamFS fetched 37 chunks totaling 21,750,752 compressed payload bytes. Windows can issue more reads than the test requests, and a tiny read can require an entire chunk. Timings include normal OS caching, with the local read first and no cache flushing. These samples measure correctness and latency for specific ranges, not whole-file equality or gameplay performance.

### CS2 launch and random reads on 17 December 2026

These are individual Windows runs on a 1 Gbps connection with different reader builds. Each started with a fresh SteamFS mount. The timer starts at process creation after depot resolution and ends at CS2's loading-screen to in-game transition. The command line was `cs2.exe -novid -condebug +map de_mirage` from the virtual drive. Windows caches were left intact.

| Reader during test | Launch to Mirage request | Request to in-game | Total |
| --- | ---: | ---: | ---: |
| Initial adaptive RAM build | 118 s | 101 s | 219 s |
| Buffer reuse and DLL prefetch | 102 s | 89 s | 191 s |
| Launch profile recording, empty profile | 141 s | 86 s | 227 s |

The recording run reached in-game state one second after the last sample shown here. SteamFS had returned 5.68 GB across 38,731 reads. Successful CDN transfers totaled 4,564 MiB compressed, including 5 MiB of repeat transfers. Distinct requested chunks accounted for 4,104 MiB compressed, or about 34.4 seconds at an ideal 1 Gbps. The decoded window held 5,540 MiB. This run measured training only. Profile replay and advance preparation have no measured game launch time yet. No run reached 30 seconds.

An independent installed-copy comparison during development used four eligible CDN hosts and an asynchronous Windows handle. Each group had 32 reads of 4 KiB.

| Dust II read group | Median | p95 |
| --- | ---: | ---: |
| Serial | 27.06 ms | 33.66 ms |
| Parallel, up to 12 concurrent | 303.93 ms | 356.76 ms |
| Different offsets in previously read chunks | 0.06 ms | 0.10 ms |

All 96 reads, the 24 standard checks and 831 archived HUD/UI icon ranges matched the installation. Comparing 64 MiB sequentially yielded 76.54 MiB/s of logical throughput including local reads. Matching icon bytes does not verify every icon rendered. These measurements came from an intermediate build and can vary with CDN load and Windows caching.

## Local tests

```powershell
dotnet run --project tests
dotnet run --project tests -- S:
dotnet run -c Release --project tests -- bench
dotnet run -c Release --project tests -- parallel T:
```

The first command exercises synthetic chunk maps, EOF, an 8 GiB seek, error cleanup, coalescing, prediction, memory limits and executable import parsing. The second also mounts temporary test volumes, checks write rejection, runs the local Windows `cmd.exe` through the drive with a fixed exit code and verifies edits after remount. The last two measure dependent and concurrent requests with local data. None of these commands contacts Steam.

## Scope and next steps

There is no Steam client registration, automatic update handling or offline mode. DRM, anti-cheat, DirectStorage, achievements, multiplayer and games with mandatory installation steps remain unverified. No executable patching or process injection is used.

### Related work

- [SteamDepotFS](https://github.com/raidertool/SteamDepotFS) already implements a cross-platform read-only Steam filesystem with WinFsp support and bounded disk caching. [MtObject/steamfs](https://github.com/MtObject/steamfs) explores Rust and FUSE. SteamFS focuses on a direct Windows read path with a bounded memory window.
- [SteamKit2](https://github.com/SteamRE/SteamKit) supplies login, product metadata and CDN decoding. [DepotDownloader](https://github.com/SteamRE/DepotDownloader) provides a reference for server selection and authorization. [ValvePython](https://github.com/ValvePython/steam/blob/master/steam/client/cdn.py) shows range selection, and [rclone mount](https://rclone.org/commands/rclone_mount/) documents cache trade-offs.
- [QRCoder](https://github.com/codebude/QRCoder) renders the optional sign-in challenge. [WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://github.com/winfsp/winfsp) supplies the Windows filesystem interface.

## License

SteamFS source code is available under the [MIT License](LICENSE). This license grants no rights to Steam content. Dependencies retain their own terms, including [WinFsp's GPLv3 license with a FLOSS exception](https://github.com/winfsp/winfsp/blob/master/License.txt), [SteamKit2's LGPL license](https://github.com/SteamRE/SteamKit/blob/3.5.0/SteamKit2/SteamKit2/license.txt), and [QRCoder's MIT license](https://github.com/codebude/QRCoder/blob/master/LICENSE.txt).
