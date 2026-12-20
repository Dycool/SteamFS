# Launch preloading and chunk transfers

Double-click a library title to preload, or launch directly from the dashboard. Opening a recognized game executable for execution on the drive also triggers preloading. SteamFS skips modified files and prioritizes files up to 256 KiB, then larger files below 64 MiB. Within each group, EXEs and DLLs come first. Preloading uses spare RAM without evicting existing entries. Repeated triggers within ten seconds or while a job is active are ignored.

**Simultaneous chunk transfers** is a per-mount maximum. At the default 32, demand reads from files over 256 KiB can occupy up to 24 slots. Background work can also occupy up to 24. Together they can occupy up to 28, leaving four for demand reads from small files. At 2, preloading is disabled. The CLI accepts `STEAMFS_TRANSFERS` from 2 through 64.

## Memory limits

The dashboard and STEAMFS_RAM_MIB accept 32 MiB through half of Windows-reported physical RAM, rounded down to MiB. A 32 GiB machine can select 16 GiB if Windows reports the full 32 GiB. The default remains 8 GiB where possible. An excessive CLI value fails before connecting. The reader still adjusts its working budget every three seconds under memory pressure. Active transfers can delay eviction after a shrink.

The budget includes decoded chunk data and estimated transfer scratch space. Windows caching, the game, indexing, per-entry overhead and other allocations are separate. The ceiling does not bound total process memory.

## Eviction order

1. Unused prefetches are first to go. New predictions cannot displace demand reads.
2. Ordinary demand chunks are next, oldest access first.
3. Chunks requested from files up to and including 256 KiB are last, oldest access first. Classification uses the entire manifest file size. A 4 KiB random read in a huge VPK bypasses retention.

The last group can protect up to half of the current reader budget in decoded bytes. Older entries above that allowance return to ordinary demand with their original age. There is no fixed reservation. Eligible files can occupy the entire cache when no small files are active. In-flight and actively used chunks remain protected from eviction in every group. Shared chunks count once and gain priority on a small-file demand hit.

## Files of 64 MiB or more

Bypassed reads skip speculative transfers and the retained chunk cache. Concurrent callers share a temporary verified transfer by chunk ID. The last caller releases it, including on failure or cancellation. Temporary buffers count toward the reader budget and can still displace cached entries under pressure. Independent requests may fetch the same chunk repeatedly. Windows can still cache filesystem pages.

## Testing

Run `cargo test --release reader::tests` for priority, retention and queue checks. With a saved Steam login, run `cargo test --release --lib cs2_launch_cache_probe -- --ignored --nocapture` for a live reader comparison. Set `STEAMFS_COMPARE_TRANSFERS=1` to include mixed archive and short reads at 16, 32 and 64 slots. These measurements exclude the filesystem and game startup.

For game comparisons, close the game and unmount between runs. Keep the RAM limit, launch path and game content the same. Time the same launch and level load several times per setting. Check the drive counters to confirm the game actually used SteamFS.
