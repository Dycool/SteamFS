# Launch preloading and chunk transfers

Double-click a library title to preload, or launch directly from the dashboard. Opening a recognized game executable for execution on the drive also triggers preloading. SteamFS skips modified files and prioritizes files up to 256 KiB, then larger files below 64 MiB. Within each group, EXEs and DLLs come first. Preloading uses spare RAM without evicting existing entries. Repeated triggers within ten seconds or while a job is active are ignored.

**Simultaneous chunk transfers** is a per-mount maximum. At the default 32, demand reads from files over 256 KiB can occupy up to 24 slots. Launch preloading runs alongside game reads, with up to 20 simultaneous launch requests. Nearby predictions can use the remaining background capacity. Combined speculative work never exceeds 24 transfers, even with a 512-slot setting. Together they can occupy up to 28, leaving four for demand reads from small files. The slider covers 16–64. The numeric field and `STEAMFS_TRANSFERS` accept 16–512.

## Memory limits

The dashboard and STEAMFS_RAM_MIB accept 32 MiB through half of Windows-reported physical RAM, rounded down to MiB. A 32 GiB machine can select 16 GiB if Windows reports the full 32 GiB. The default remains 8 GiB where possible. An excessive CLI value fails before connecting. The reader still adjusts its working budget every second under memory pressure. Active transfers can delay eviction after a shrink.

The budget includes decoded chunk data and estimated transfer scratch space. Windows caching, the game, indexing, per-entry overhead and other allocations are separate. The ceiling does not bound total process memory.

## Eviction order

1. Unused prefetches are first to go. New predictions cannot displace demand reads.
2. Older 12-second demand groups go first. Within each group, files over the low-priority threshold (default 128 MiB) go first.
3. Ordinary demand chunks are next, oldest access first.
4. Chunks requested from files below the high-priority threshold (default 64 MiB) are last, oldest access first. Classification uses the entire manifest file size.

The last group can protect up to half of the current reader budget in decoded bytes. Older entries above that allowance return to ordinary demand with their original age. There is no fixed reservation. Eligible files can occupy the entire cache when no small files are active. In-flight and actively used chunks remain protected from eviction in every group. Shared chunks count once and gain priority on a small-file demand hit.

## Learning launch order

SteamFS records up to 16,384 distinct chunk IDs across all file sizes in request order during the first 90 seconds after a preload trigger. The per-account `metadata/<profile>/<app>.launch` file holds up to 320 KiB of IDs and no game bytes. Remove it while unmounted to forget the sequence. On later launches, matching IDs from current unmodified assets are requested before unlearned high-priority chunks. Unseen archive chunks remain demand-only. Each request fetches only missing SteamPipe chunks that intersect the requested range. Concurrent callers share the transfer. SteamFS verifies and retains each decoded chunk in the adaptive RAM window and copies only requested bytes. A chunk shared with a higher-priority file is promoted on demand. Eviction or unmount releases the data. Windows can still cache filesystem pages.

## Testing

Run `cargo test --release reader::tests` for priority, retention and queue checks. With a saved Steam login, run `cargo test --release --lib cs2_launch_cache_probe -- --ignored --nocapture` for a live reader comparison. Set `STEAMFS_COMPARE_TRANSFERS=1` to include mixed archive and short reads at 16, 32 and 64 slots. These measurements exclude the filesystem and game startup.

For a metadata-only replay, set `STEAMFS_READ_TRACE` to a UTF-8 TSV file and run the live probe above. Use one row per request with decimal byte offset, byte length and game-relative path, without a header. The probe compares compressed demand bytes with and without archive reuse, assuming unlimited retention, serial requests and no background downloads. It skips unmatched paths. The old model counts concurrent duplicate requests separately, so savings can be overstated. This is a traffic estimate, not a launch timer.

For game comparisons, close the game and unmount between runs. Keep the RAM limit, launch path and game content the same. Time the same launch and level load several times per setting. Check the drive counters to confirm the game actually used SteamFS.
