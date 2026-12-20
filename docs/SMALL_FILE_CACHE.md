# Small-file retention experiment

A map stream can keep many transfers busy. Reopening hundreds of small files can instead spend most of its time waiting for individual CDN requests. This experiment targets repeat reads after a scan. It cannot accelerate the first miss for an unrelated file. It does not preload every small file or change read-ahead depth.

## Memory limits

The dashboard and STEAMFS_RAM_MIB accept 32 MiB through half of Windows-reported physical RAM, rounded down to MiB. A 32 GiB machine can select 16 GiB if Windows reports the full 32 GiB. The default remains 8 GiB where possible. An excessive CLI value fails before connecting. The reader still adjusts its working budget every three seconds under memory pressure. Active transfers can delay eviction after a shrink.

The budget includes decoded chunk data and estimated transfer scratch space. Windows caching, the game, indexing, per-entry overhead and other allocations are separate. The ceiling does not bound total process memory.

## Eviction order

1. Unused prefetches are first to go. New predictions cannot displace demand reads.
2. Ordinary demand chunks are next, oldest access first.
3. Chunks requested from files up to and including 256 KiB are last, oldest access first. Classification uses the entire manifest file size. A 4 KiB random read in a huge VPK remains ordinary demand.

The last group can protect up to half of the current reader budget in decoded bytes. Older entries above that allowance return to ordinary demand with their original age. There is no fixed reservation. A map can occupy the entire cache when no small files are active. In-flight and actively used chunks remain protected from eviction in every group. Shared chunks count once and gain priority on a small-file demand hit.

## How to compare

Run cargo test --release reader::tests to check scan resistance, promotion, eviction and pressure handling. The synthetic scan uses eight equal-size slots, four small-file demands followed by 96 distinct large-file chunks. All four original entries should survive. Pure demand LRU would retain zero.

For a real A/B test, compare against df58a5e7 on the same depot manifests with identical RAM, read mode and transfer settings. Start each run with a fresh mount. Read a fixed set of small assets, stream a map larger than the chosen cache, then reopen the same assets in a shuffled order. Record differences in reader hits, misses and CDN bytes during the final pass, plus elapsed time and map throughput. Repeat several times and report medians. Windows may serve reads before they reach SteamFS, so check that reader counters actually advance. Also test a map-only replay for regressions.

The 256 KiB threshold and half-budget allowance are experimental. A workload dominated by repeated offsets inside large archives may benefit less or lose hits. No real-game speedup has been measured yet.
