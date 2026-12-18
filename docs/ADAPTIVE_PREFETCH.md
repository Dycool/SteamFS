> Historical notes from the earlier implementation. See [Rust benchmarks](RUST_BENCHMARKS.md) and [current commands](../README.md).

# Adaptive read-ahead and speculative chunk fetching

**Status:** Preferred development direction (17 December 2026).

## Decision

SteamFS should first optimize its generic, real-time read path instead of depending on pre-recorded LoadMaps, community training data, per-game profiles or developer cooperation.

A Steam game should see an ordinary filesystem: original paths, sizes and exact bytes from authorized Steam CDN content. No game modifications, process injection, or DRM bypass are required by the design.

The objective is to minimize game-visible stalls and permanent asset storage, not to promise that a remote cache miss is as fast as an NVMe read. Existing opt-in launch profiles may remain for controlled comparison, but are not a prerequisite or the primary performance roadmap. Do not remove working functionality until the replacement has been benchmarked.

## Why this matters

Bandwidth and latency are separate limits. At an ideal 1 Gbps, a transmitted 1 MiB chunk takes about 8.4 ms to transfer, before request latency, CDN processing, verification and decompression. Even a faster link does not eliminate round-trip delay.

A sequence of 1,000 dependent reads with 10 ms of waiting per read can take 10 seconds, regardless of how few bytes each read requests. Concurrent independent requests can hide latency, but a true dependency cannot be parallelized without either predicting the next request or obtaining the dependent information earlier.

A game issuing synchronous operations may also create artificial dependencies: future independent operations are not visible to SteamFS until the game issues them. A filesystem cannot safely reorder these unknown operations. It can only fetch likely data speculatively and return exact bytes when requested.

## CPU-inspired design

| CPU concept | SteamFS equivalent |
| --- | --- |
| Cache line | SteamPipe chunk |
| Spatial locality | Cache adjacent bytes and prefetch neighboring chunks |
| Temporal locality | Keep frequently reused chunks |
| Instruction prefetch | Sequential and stride-based read-ahead |
| Out-of-order execution | Schedule independent, known chunk transfers concurrently |
| Branch prediction | Speculate about likely next access patterns |
| Misprediction | Cancel or evict unused speculative data |

This is an analogy, not a claim that arbitrary application-level dependencies can be resolved by a filesystem.

SteamPipe already provides independently downloadable chunks, commonly around 1 MiB. A 4 KiB read inside a 1 MiB chunk may require fetching the whole chunk; the other 255 aligned 4 KiB regions then become potential RAM cache hits. Use actual manifest offsets and lengths rather than assuming fixed-size chunks.

## Proposed read path

1. Resolve the requested byte range to the pinned manifest's chunk identifiers.
2. Serve verified RAM cache hits immediately.
3. Coalesce concurrent misses for the same chunk into a single in-flight transfer.
4. Prioritize demand reads above speculative requests; promote existing in-flight speculation when it becomes a demand read.
5. Observe recent accesses and schedule bounded generic read-ahead.
6. Verify and decode chunks, then deliver only the requested bytes through WinFsp.
7. Evict speculative or stale data when the memory budget is reached.

Keep file contents independent of prediction accuracy. Incorrect predictions may waste bandwidth and memory, but must never produce incorrect bytes or change filesystem semantics. Local writable overlays must remain authoritative for modified ranges.

## Real-time prefetch strategies

Implement incrementally, with each strategy independently measurable and disableable.

- **Sequential read-ahead:** detect increasing offsets in a file and expand the window while the prediction hit rate remains high. Shrink the window when the access pattern changes.
- **Stride prediction:** detect repeated offset deltas, including noncontiguous chunk accesses.
- **Short-lived correlation:** use recent chunk/file sequences from the active mount to anticipate recurring accesses. Keep the model bounded and transient; no offline training or persistent LoadMap required.
- **Request coalescing:** combine overlapping demand ranges and deduplicate them at the manifest-chunk level. Do not assume the CDN has a multi-chunk batching API.
- **Adaptive concurrency:** use observed throughput, round-trip time, queued demand, decoder capacity and memory pressure to tune transfer concurrency. More parallel requests do not necessarily mean faster reads.
- **Priority scheduling:** reserve capacity for demand misses, prefer near-term predictions over speculative distant requests, and cancel queued unnecessary work. Never cancel work still needed by another reader.
- **Memory-aware caching:** allocate on demand within a configurable bounded RAM window; retain valuable demand hits, preferentially evict unused speculation and account for in-flight/decompression buffers. Avoid growing the cache until Windows starts paging.

No per-game rules, executable-format knowledge or proprietary engine integration should be necessary for the generic path. Existing special-case optimizations can be benchmarked separately. Prefer persistent HTTP connections and the best protocol actually supported by the authorized CDN endpoint. HTTP/3/QUIC is optional, not assumed; negotiate or fall back to supported HTTP versions. Respect CDN limits, back off on errors and avoid unbounded speculative traffic.

## Current baseline (from the repository README)

SteamFS already exposes a bounded RAM window, coalesces identical requests, uses up to 16 parallel transfers and can prefetch up to ten following chunks. It also has opt-in launch profile recording/preparation. These features provide a starting point rather than requiring a rewrite.

The README records CS2 cold launches into Mirage of 219 s, 191 s and 227 s using different reader builds. The training run fetched 4,564 MiB of compressed CDN payload, of which 4,104 MiB was distinct requested data (approximately 34.4 s at an ideal 1 Gbps). These are not controlled comparisons, and profile replay has no measured launch time in that record.

An intermediate CS2 test also reported serial read median 27.06 ms, parallel group median 303.93 ms (up to 12 concurrent), and a warm-chunk median of 0.06 ms. The groups are not necessarily equivalent workloads, but the result makes it especially important to test queueing, contention and concurrency rather than simply increasing the number of transfers.

## Benchmark before adding LoadMaps

Compare the same authorized game build, same path and network conditions, with repeated runs:

1. Installed SSD reference.
2. SteamFS demand-only.
3. Demand + fixed sequential read-ahead.
4. Demand + adaptive sequential/stride read-ahead.
5. Demand + bounded online correlation and adaptive concurrency.
6. Existing opt-in launch-profile replay as an optional research comparison, not a dependency.

Test synthetic sequential, strided, random, overlapping and dependent reads; then cold launch, level transition and sustained gameplay. Separate cold and warm cache conditions. Keep the timer inclusive of any preparation or initial fetch. Reuse local test data when possible for stress testing rather than generating unnecessary CDN load.

Record:
- time to menu and playable state; level-transition latency;
- cache-hit and useful-prefetch rates, including bytes fetched but never used;
- p50/p95/p99 demand-read latency, queue wait and game-visible stalls;
- network payload, repeat downloads and useful throughput;
- resident RAM, OS cache and paging activity, CPU/decompression cost;
- frame-time spikes and integrity checks against known original content.

Use the same trace or scripted workload for comparative runs, vary network conditions and cache limits, and report repeated statistics rather than treating a single observation as universal.

## Implementation order

- [ ] Instrument demand vs speculative traffic and queue latency.
- [ ] Establish a reproducible demand-only reference and correctness tests.
- [ ] Tune request coalescing, scheduling and bounded adaptive concurrency.
- [ ] Implement and tune generic sequential and stride prediction.
- [ ] Evaluate short-lived correlations only if simpler strategies are insufficient.
- [ ] Validate RAM limits, disconnect/retry handling, and prediction cancellation.
- [ ] Compare actual gameplay and optional legacy profiles.
- [ ] Revisit persistent LoadMaps only if measurements demonstrate a meaningful remaining need.

## Non-goals and limits

- No claim of guaranteed zero physical disk writes: Windows caching, paging and local overlays can cause I/O.
- No guarantee all Steam games are compatible or play smoothly; anti-cheat, DirectStorage, game initialization and mandatory installation steps require testing.
- No unauthorized content access, ownership bypass or changes to existing installations.
- No guarantee of SSD-equivalent cold-miss latency: physical latency and available bandwidth remain limits.
- No mandatory per-game loading profiles or community telemetry.

The preferred architecture is a transparent, reactive filesystem with CPU-inspired adaptive prefetching, not a game-specific prediction database.

## References

- [SteamPipe content structure](https://partner.steamgames.com/doc/sdk/uploading)
- [QUIC — RFC 9000](https://www.rfc-editor.org/rfc/rfc9000)
- [HTTP/3 with .NET HttpClient](https://learn.microsoft.com/en-us/dotnet/core/extensions/httpclient-http3)
- [AppStreamer (related predictive streaming research)](https://arxiv.org/abs/2001.08169)
- [Valve related patent US11123634B1](https://patents.google.com/patent/US11123634B1/en) — review applicable claims before distribution of new predictive functionality; this design note is not a freedom-to-operate assessment.
