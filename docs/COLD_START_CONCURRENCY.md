> Historical notes from the earlier implementation. See [Rust benchmarks](RUST_BENCHMARKS.md) and [current commands](../README.md).

# Why cold launches leave bandwidth unused

SteamFS can run up to 16 chunk transfers at once. During the 136-second CS2 launch into Mirage, it spent 111.6 seconds with just one to three distinct chunks pending on behalf of the game. Raising the transfer limit alone would do little during those intervals. SteamFS needs to identify useful work earlier.

## How waiting adds up

Suppose a game reads a texture, a model and a sound. Each needs a different chunk that takes 50 ms to download, decode and verify. If the game waits for each read to finish before issuing the next, those waits add up.

```text
                  0 ms       50 ms      100 ms     150 ms
Serial reads      | texture  | model    | sound    |

Overlapping reads | texture  |
                  | model    |
                  | sound    |
```

In the ideal case, three independent reads finish in about 50 ms. In practice, they share bandwidth and CPU time. The filesystem also has limited visibility. A game may issue independent reads one at a time, or it may need to parse an index before it knows the offset of the next asset. SteamFS can overlap known requests immediately. It can only guess at requests the game has yet to issue.

## What the cold run showed

The [launch measurements](PARALLEL_READS.md) used a fresh SteamFS process with empty RAM, no saved access history and no advance downloads. CS2 requested Mirage after 82 seconds and reached the in-game event 54 seconds later. Mounting added seven seconds. Windows, Steam and CDN caches were left intact.

| Distinct pending demand chunks | Time in the first 135 seconds |
| --- | ---: |
| 1 | 38.1 s |
| 2–3 | 73.5 s |
| 4 or more | 11.2 s |

The sample ended one second before the in-game event. These counters include queued chunks and copies, count shared requests once and exclude predictions the game hasn't requested. The remaining 12.2 seconds had no pending demand. The game could also do other work while reads were pending, so these numbers don't directly measure time lost to stalls.

SteamFS transferred 4,320 MiB of compressed data in those 135 seconds, averaging 32 MiB/s. At the same payload size, the 60-second target requires an average of 72 MiB/s. A 1 Gbit/s link has a theoretical ceiling of about 119 MiB/s, or roughly 36 seconds for the payload alone. That leaves room on the link, but doesn't establish that the game's dependencies, decoding and initialization can fit into a minute.

## Making more useful reads overlap

CPUs hide memory latency by caching recently used data, prefetching likely future accesses and executing independent work while other operations wait. SteamFS can apply similar ideas to chunks. Unlike a CPU, it can't inspect the game's upcoming instructions through the filesystem interface.

The [adaptive prefetch design](ADAPTIVE_PREFETCH.md) already covers sequential reads, repeated strides and short-lived correlations. The next experiments should focus on first launches across games.

1. Track several independent scans within one file. Alternating reads from two regions can look like random seeks to a predictor that remembers only one stream.
2. Test whether file opens and recurring cross-file access patterns predict the next read. Measure directory enumeration separately because browsing a folder can touch many files that will never be read.
3. Use spare capacity for high-confidence predictions. Reserve slots for demand, promote predictions when requested and cancel queued guesses when the pattern changes.
4. Measure how often predictions finish **before** demand arrives. Track late predictions separately from ready RAM hits, alongside unused bytes, memory pressure and actual launch time.

Keep prediction state in memory for the current mount. Compare fresh launches without saved profiles, SSD asset caching or game-specific rules. A successful predictor reduces time to playable state while preserving byte accuracy and local writes. Higher network utilization alone can just mean more wasted downloads.
