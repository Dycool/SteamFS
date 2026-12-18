# Parallel read measurements

Windows x64, WinFsp 2.2, 18 December 2026. The measurements below separate the application, Windows filesystem path and mount reader. All launch profiles, preparation, executable parsing and engine-specific prefetch were off. Raw test timings include scheduler and timer effects.

## Overlapping reads to the same file

Use a free drive letter. This test needs no account or network. It compares the same 48 random 4 KiB reads with 12 workers, a fixed 12-transfer limit, a fresh 32 MiB reader and a deterministic 64 KiB chunk source. Each fetch requests a 20 ms delay. Windows timer granularity made actual fetches closer to 31 ms in this test. Each read is checked byte for byte.

```powershell
$env:STEAMFS_WINDOWS_CACHE = '0'
dotnet run -c Release --project tests -- parallel T:
$env:STEAMFS_WINDOWS_CACHE = '1'
dotnet run -c Release --project tests -- parallel T:
```

Median batch times in ms across three repetitions, measured during development with the same demand-only reader in each column. The actual run used the enabled setting first.

| Path | Windows cache off | Windows cache on |
| --- | ---: | ---: |
| Direct reader control | 121.7 | 121.9 |
| One handle, asynchronous callers | 1,458.5 | 134.3 |
| One handle, blocking callers | 1,458.5 | 133.6 |
| Twelve handles to one file | 1,456.8 | 133.5 |
| Twelve files | 121.3 | 134.7 |

This improvement was specific to same-file concurrency. Separate files already overlapped. An earlier check also showed only two simultaneous transfers through one handle with caching off and twelve with caching on. WinFsp's [open path](https://github.com/winfsp/winfsp/blob/master/src/sys/create.c) controls cache support and its [read path](https://github.com/winfsp/winfsp/blob/master/src/sys/read.c) can require exclusive access to flush a cached file during a noncached read. These tests did not trace kernel locks.

## Prediction on dependent requests

Run `dotnet run -c Release --project tests -- bench`. Every workload awaits its previous read before issuing another. The reader starts empty for each of three repetitions. Each batch checks 48 reads of 4 KiB, one per selected 64 KiB chunk. The scan visits consecutive chunks, the stride skips six chunks each step, the random permutation uses seed 847 and the seek workload jumps after each group of eight. Each table entry is median elapsed ms at requested delays of 5 ms / 20 ms.

| Pattern | Demand only | Fixed four | Adaptive sequential | Adaptive with strides |
| --- | ---: | ---: | ---: | ---: |
| Scan | 749 / 1,494 | 172 / 343 | 110 / 219 | 109 / 219 |
| Stride | 749 / 1,495 | 749 / 1,495 | 749 / 1,494 | 140 / 280 |
| Random | 749 / 1,494 | 746 / 1,493 | 748 / 1,493 | 748 / 1,494 |
| Short scans with jumps | 747 / 1,494 | 280 / 560 | 342 / 685 | 342 / 684 |

The adaptive reader made zero predictions on the seeded random workload. At 20 ms delay the game-like short scans consumed 108 of 177 predictions over three runs. Fixed read-ahead consumed 108 of 180 and was faster on that pattern. The scan used 138 of 168 adaptive predictions and the stride used 132 of 156. A prediction joined in flight counts as used.

## Steam CDN comparison

The installed-copy test uses CS2 build 27459479, depot 2347770, manifest 2937179926468589707. Run `dotnet run -c Release --project tests -- cs2 T:` with the game closed. It verifies the installed manifest and checks the same 32 additional seeded offsets against a local file, the mounted file and a separate direct reader. Each group uses up to 12 concurrent requests. The direct reader reuses the Steam session with a fresh RAM window. Its connections or CDN data may already be warm. The original blocking group uses a different set of offsets. Handles are acquired once outside the timed loops.

One paired run during tuning, before increasing the default starting concurrency from 8 to 12, produced the following elapsed times.

| 32 reads | Cache off | Cache on |
| --- | ---: | ---: |
| Blocking parallel group | 1,002 ms | 436 ms |
| Mounted asynchronous group | 825 ms | 400 ms |
| Direct reader asynchronous group | 441 ms | 331 ms |

With caching enabled, mounted asynchronous p50/p95/p99 were 104/201/247 ms. The local group took 3.5 ms total. A separate fixed-12 run took 337 ms mounted and 325 ms direct. All comparisons included byte checks. The network varied between runs, and the mounted results include Windows behavior. These are individual observations.

With the revised adaptive settings, a separate check after the live map loaded took 395 ms for the mounted asynchronous group, 485 ms for the direct reader and 4 ms locally. The blocking group took 530 ms. Sequential comparison throughput was 53.43 MiB/s. All 24 standard checks, both sets of seeded reads and 831 icon ranges matched the installation.

## Live launch checks

The same Windows client launched CS2 from a fresh library mount with `-novid -condebug +map de_mirage`. The start of the mount includes SteamFS sign-in and manifest lookup with the desktop Steam client already running. The end is the game's transition from loading screen to in-game on a local server. OS and CDN caches were left intact. Both runs used the generic Adaptive mode and an 8 GiB maximum. Steam denied depot 2347777 in both runs. Both reached Mirage without a reported filesystem read error.

| Reader | Mount to process | Process to map request | Map request to in-game | Process to in-game | Mount to in-game |
| --- | ---: | ---: | ---: | ---: | ---: |
| Initial, starts at 8 transfers | 5 s | 101 s | 70 s | 171 s | 176 s |
| Revised, starts at 12 and reduces prediction depth after seeks | 5 s | 96 s | 69 s | 165 s | 170 s |

Near the in-game transition, unused predictions totaled 635 MB in the first run and 336 MB in the second. The first sample was four seconds before the transition and the second one second after. The second sample showed 4,495 MiB of compressed CDN traffic, 4,175 MiB of distinct demand, zero repeat MiB and 5,899 MiB of decoded buffers. Of 1,080 completed predictions, 658 were used. Peak simultaneous transfers reached 13. Approximate p95 times were 0.023 ms for demand admission, 110 ms for transfer including decoding and 85 ms for reader calls.

Each build ran once. The result cannot isolate the effect of each tuning change or establish a reproducible launch speedup across games. These checks do not measure frame times or sustained multiplayer behavior. The 30-second target was not reached.
