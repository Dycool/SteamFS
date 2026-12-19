# SteamFS measurements

## Directory browsing

The PowerShell test enumerated each immediate `Files` directory on a real 332-game WinFsp library. Times include enumeration and per-game process sampling, starting after mount. Latencies cover nonempty folders. Steam blocked seven games. The new build returned seven empty directories and the other 325 entry counts matched the baseline. This is one library and network connection.

| Pass | Total | Median per game | 95th percentile | Slowest | Process private memory |
| --- | ---: | ---: | ---: | ---: | ---: |
| Original first pass | 560.93 s | 1388 ms | 3333 ms | 10129 ms | 1738 MiB |
| First index build | 80.64 s | 0.478 ms | 928 ms | 7310 ms | 88 MiB |
| New process, saved metadata | 6.29 s | 0.266 ms | 0.575 ms | 1485 ms | 38 MiB |
| Repeat on that mount | 0.83 s | 0.261 ms | 0.532 ms | 2.551 ms | 38 MiB |

The initial indexing run preceded the final shortcut for unchanged manifests. The first remount attempted to reauthorize every depot and hit 12 timeouts. The final remount above reused complete listings after checking the account library and current manifest IDs. The two final passes had zero enumeration errors. A first visit can still block on Steam until indexing reaches that game.

A separate recursive walk enumerated 77,208 directories and 1,028,238 files in 12.46 s. File sizes summed to 4,788,648,370,597 bytes. Windows reported 4,788,648,370,176 bytes used, a difference of 421 bytes after allocation-unit rounding. The compressed index used 12.01 MiB. Reader counters showed no game chunk downloads during the directory tests. Fetching Steam catalog and manifest metadata does use network bandwidth.

Reproduce with `./tests/folders.ps1 -Drive S: -Passes 2` and the recursive test in the [README](../README.md).

## Predicting first-launch reads

## Current reader changes

The RAM window now indexes eviction candidates by prediction status and recency. An unneeded prediction cannot displace a chunk the game requested. Two demand slots stay available when speculation is admitted. On a five-run synthetic test with 8,192 entries, the median time for 2,048 replacements fell from 205.38 ms to 0.713 ms. Run `cargo test --release --lib eviction_cost -- --ignored --nocapture`. This measures metadata operations only. It excludes payload allocation, wiping, network and decoding and does not establish a game launch improvement.

Library and Explorer requests for a game's manifests now share a single lookup. Server discovery overlaps product metadata. A live CS2 inspection before account-only mounting found two Windows launch entries with no game chunk downloads. To test a logged-in account, run `cargo test --release --lib inspect_cs2_without_game_downloads -- --ignored --nocapture` after signing in.

## Real game trials

The following timings predate account-only mounting. All current mounts require sign-in.

Each row starts with a new SteamFS process, an empty reader, no launch profile and no advance download. CS2 ran from the virtual drive with `-novid -condebug +map de_mirage`. The clock runs from process creation through the console transition from the loading screen to the in-game state. Mount setup is excluded. The map request alone is an intermediate milestone. Windows, Steam, shader and CDN caches were left intact.

| Implementation and predictor | Login | Map request | Map load | Total |
| --- | --- | ---: | ---: | ---: |
| Previous Adaptive with shadow scoring | Account | 85 s | 60 s | 145 s |
| Previous NextChunk | Account | 82 s | 51 s | **133 s** |
| Previous MultiStream | Account | 82 s | 57 s | 139 s |
| Rust NextChunk, initial decoder and caching settings | Account | 137 s | 71 s | 208 s |
| Rust NextChunk, Windows caching and separate decode workers | Anonymous | 171 s | 64 s | 235 s |
| Rust MultiStream, adaptive CDN routing | Anonymous | 131 s | 76 s | **207 s** |

The initial account run listed 332 entries. Steam later rejected the saved session. Anonymous trials used the same main manifest and binary depot but skipped several restricted depots. Tests used isolated write overlays. These were single runs. Network conditions, route selection and background build load varied. The later Rust HTTPS stack and GUI have passed read tests but have no full-game timing here. The 133-second result belongs to the retired implementation.

## Automatic selection

The desktop now uses Auto. It starts with nearby chunks, uses MultiStream for sustained reads and repeating strides, and backs off after unrelated jumps. The deterministic comparison below counts early hits across seven synthetic traces. Each trace has 128 requests. Run `cargo test --release --lib compare_policies -- --nocapture` to reproduce it.

| Policy | Sequential | Two streams | Four streams | Reordered | Noisy stride | Random | Repeated | Total |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Auto | 126 | 126 | 122 | 124 | 96 | 0 | 0 | 594 |
| MultiStream | 126 | 125 | 121 | 123 | 96 | 0 | 0 | 591 |
| NextChunk | 0 | 126 | 124 | 63 | 0 | 9 | 0 | 322 |

On random reads Auto proposed 5 chunks and NextChunk proposed 125. These results measure simulated timing and wasted requests. The newer policy has no full-game launch time yet.

## Earlier live trace

NextChunk had the most early matches in a common live trace and the fastest previous account launch. It was the original default. MultiStream is the lower-traffic alternative for interleaved or reordered reads and achieved the best Rust time so far. The two Rust anonymous runs changed routing as well as policy, so their difference cannot establish a winner by itself.

The earlier observation harness evaluated simplified rules inspired by [the surveyed engines](PREDICTIVE_READ_ENGINES.md). It ran them against the same 26,343 live read requests spanning 6,369 distinct file/chunk positions. No candidate downloads were issued by the observer. Each position counted once. Early means a lead of at least 50 ms. Unused traffic estimates the compressed cost of proposed positions still untouched at the in-game sample. This excludes real scheduler pressure, queueing and eviction.

| Prediction rule | Early | Matched | Proposed | Unused MiB |
| --- | ---: | ---: | ---: | ---: |
| One-block lookahead (NextChunk) | 1437 | 2201 | 3705 | 1145 |
| Four streams, stride vote, early scan (MultiStream) | 710 | 1123 | 2156 | 810 |
| Combined without early scan | 535 | 936 | 1532 | 440 |
| Selective combined | 535 | 936 | 1530 | 438 |
| Zfetch-style scan | 483 | 927 | 1365 | 320 |
| TaP-style streams | 429 | 860 | 1226 | 267 |
| Adaptive | 368 | 709 | 1156 | 327 |
| JuiceFS-style sessions | 330 | 668 | 940 | 201 |
| Leap-style stride vote | 43 | 205 | 205 | 0 |
| Probability graph | 0 | 0 | 0 | 0 |
| Mithril-style recurrence | 0 | 0 | 0 | 0 |

These are SteamFS implementations of prediction ideas. No upstream filesystems were installed for benchmarking. Association rules need previously seen items. In the Rust synthetic repeating trace with 16 resident positions, the probability graph produced 94 early matches and the recurrence rule 62. MultiStream produced 126 on the sequential trace and 123 on the reordered trace. Leap produced 109 on the noisy stride trace. Compare all eleven rules over seven deterministic traces with `cargo test --release --lib compare_policies -- --nocapture`. Each simulated request is 4 KiB in a 64 KiB chunk, 30 ms apart.

## Installed CS2 comparison

The Rust test uses a matching installed manifest only for expected bytes. On depot 2347770, manifest 2937179926468589707, all 24 fixed 64 KiB ranges, the VPK index, 831 HUD icon ranges and the random reads matched. This checks data integrity. In-game rendering and the Windows shell icon need separate visual checks.

| Mounted random 4 KiB group | Elapsed |
| --- | ---: |
| 32 serial | 1.153 s |
| 64 at depth 12 | 1.115 s |
| Same 64 repeated | 4.65 ms |

The groups use different offsets in the same archive with prediction enabled. They include file open, seek and thread overhead. They do not measure a ProjFS comparison. On a separate writable test mount, create, append, replacement rename, truncate, zero extension and deletion passed.

To reproduce, mount `SteamFS.exe mount 730 2347770 U:` and copy its printed manifest ID. In a separate PowerShell terminal run the following, then unmount U.

```powershell
$env:STEAMFS_TEST_ROOT = 'U:\'
$env:STEAMFS_TEST_MANIFEST = '2937179926468589707' # replace with the current ID
cargo test --release --test cs2 -- --ignored --nocapture
```

## Windows backend

[WinFsp](https://winfsp.dev/apiref/) gives the Rust provider file callbacks on a drive letter. [ProjFS](https://learn.microsoft.com/en-us/windows/win32/projfs/cache-state) projects a tree through a local filesystem cache. [Cloud Files streaming](https://learn.microsoft.com/en-us/windows/win32/api/cfapi/ne-cfapi-cf_hydration_policy_modifier) allows Windows to skip disk persistence without requiring it. SteamFS keeps explicit control over its own RAM-only download window and stores local writes separately. These design differences alone do not quantify driver overhead.
