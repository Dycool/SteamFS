# Predicting first-launch reads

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

## Choosing the default

NextChunk had the most early matches in a common live trace and the fastest previous account launch. It remains the provisional default. MultiStream is the lower-traffic alternative for interleaved or reordered reads and achieved the best Rust time so far. The two Rust anonymous runs changed routing as well as policy, so their difference cannot establish a winner by itself.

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

To reproduce, mount `steamfs-cli.exe mount 730 2347770 U:` and copy its printed manifest ID. In a separate PowerShell terminal run the following, then unmount U.

```powershell
$env:STEAMFS_TEST_ROOT = 'U:\'
$env:STEAMFS_TEST_MANIFEST = '2937179926468589707' # replace with the current ID
cargo test --release --test cs2 -- --ignored --nocapture
```

## Windows backend

[WinFsp](https://winfsp.dev/apiref/) gives the Rust provider file callbacks on a drive letter. [ProjFS](https://learn.microsoft.com/en-us/windows/win32/projfs/cache-state) projects a tree through a local filesystem cache. [Cloud Files streaming](https://learn.microsoft.com/en-us/windows/win32/api/cfapi/ne-cfapi-cf_hydration_policy_modifier) allows Windows to skip disk persistence without requiring it. SteamFS keeps explicit control over its own RAM-only download window and stores local writes separately. These design differences alone do not quantify driver overhead.
