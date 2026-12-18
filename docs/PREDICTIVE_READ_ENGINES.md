> Historical notes from the earlier implementation. See [Rust benchmarks](RUST_BENCHMARKS.md) and [current commands](../README.md).

# Real-time read prediction for a first launch

The [cold-start measurements](COLD_START_CONCURRENCY.md) point to a specific question. How often do apparently random reads come from several predictable streams mixed together? SteamFS currently tracks a single access pattern per file in its default adaptive reader. The following projects suggest ways to recognize more patterns during a fresh mount. These are research references and proposed experiments.

## OpenZFS Zfetch and TaP — separate interleaved streams

Consider these chunk indices in a single large archive.

```text
Observed    1, 500, 2, 501, 3, 502, 4, 503
Stream A    1, 2, 3, 4          candidates 5, 6
Stream B    500, 501, 502, 503  candidates 504, 505
```

[OpenZFS Zfetch](https://github.com/openzfs/zfs/blob/master/module/zfs/dmu_zfetch.c) tracks multiple streams, tolerates some request reordering and retires stale streams. Its default limit is eight per file. See the [tuning documentation](https://openzfs.github.io/openzfs-docs/Performance%20and%20Tuning/Module%20Parameters.html) for the controls.

The [TaP storage prefetcher](https://www.usenix.org/legacy/events/fast08/tech/full_papers/li/li_html/index.html) records where a stream would continue. A later request matching that prediction provides evidence for starting read-ahead. For SteamFS, recording a candidate offset costs little compared with downloading an entire chunk on the first observation.

**First experiment.** Track up to four live streams per active file. Match a demand read to the closest expected byte range, retain the other streams across seeks and expire inactive candidates. Resolve predictions against actual manifest chunk boundaries. Test two alternating scans, reordered reads and uniformly random reads before a real game launch.

## Leap — recognize a stride through interruptions

[Leap](https://github.com/SymbioticLab/Leap) looks for a majority among recent address differences. In the sequence below, five of seven differences are +5, even though a single unrelated read creates two large jumps.

```text
Reads       10, 15, 20, 25, 800, 30, 35, 40
Differences    +5, +5, +5, +775, -770, +5, +5
```

Test a short, bounded history of byte differences per stream. Verify the majority before predicting and reduce the distance when confidence falls. The [USENIX paper](https://www.usenix.org/conference/atc20/presentation/al-maruf) evaluates remote memory over RDMA with a redesigned kernel data path. Its speedups cannot be transferred directly to Steam CDN reads.

## JuiceFS — limit remote work

The [JuiceFS reader](https://github.com/juicedata/juicefs/blob/main/pkg/vfs/reader.go) maintains two read sessions per file reader and adjusts read-ahead as demand changes. Its [cache guide](https://github.com/juicedata/juicefs/blob/main/docs/en/guide/cache.md) explains how sparse access can waste bandwidth. SteamFS already fetches a whole SteamPipe chunk for a small miss. The useful question is when to fetch another chunk.

Allocate one shared speculation budget across all streams. Keep slots available for demand, promote matching transfers, and withdraw stale queued predictions. Retain the existing adaptive RAM limit and local write overlay.

## libCacheSim — compare predictors

[libCacheSim](https://github.com/cacheMon/libCacheSim/blob/develop/doc/quickstart_cachesim.md) supports one-block lookahead, Mithril and probability graphs. Use one-block lookahead as a baseline. Association predictors are worth testing when file or chunk sequences recur within one launch. They have little evidence for a sequence seen only once.

## How to decide what ships

1. Run each predictor in observation mode first. Count predictions that match later demand and measure how much lead time they provide. Keep only bounded, in-memory state and discard it on unmount.
2. Enable downloads for promising predictions. Count ready hits, late transfers joined by demand, unused bytes and evictions separately. A correct guess made too late can still leave the game waiting.
3. Compare repeated fresh mounts against the existing Adaptive mode across games. Use no recorded profiles, advance downloads, installed assets or SSD asset cache. Report mount time and time to playable state separately.
4. Require byte comparisons and overlay tests to pass. Prefer a shorter launch at bounded memory and traffic over a higher count of concurrent transfers.
