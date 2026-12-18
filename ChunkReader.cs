
using System.Diagnostics;
using System.Security.Cryptography;
using System.Runtime.InteropServices;
using static SteamKit2.DepotManifest;

namespace SteamFS;

// The manifest owns this list. Sort and validate once, then never mutate it while mounted.
internal sealed class DepotFile
{
    public ulong Size { get; }
    public IReadOnlyList<ChunkData> Chunks { get; }

    public DownloadChunk? Download { get; }
    public string Name { get; }
    public string Hash { get; }

    public DepotFile(FileData data, DownloadChunk? download = null)
    {
        Download = download;
        Name = data.FileName;
        Hash = Convert.ToHexString(data.FileHash);
        Size = data.TotalSize;
        data.Chunks.Sort((a, b) => a.Offset.CompareTo(b.Offset));
        ulong next = 0;
        foreach (var chunk in data.Chunks)
        {
            if (chunk.Offset != next || chunk.UncompressedLength is 0 or > 4 * 1024 * 1024
                || chunk.CompressedLength is 0 or > 5 * 1024 * 1024 || chunk.ChunkID?.Length != 20)
                throw new InvalidDataException($"Invalid or unsupported chunk in {data.FileName}.");
            next += chunk.UncompressedLength;
        }
        if (next != Size)
            throw new InvalidDataException($"Incomplete chunk map in {data.FileName}.");
        Chunks = data.Chunks;
    }

    public int FindChunk(ulong offset)
    {
        int low = 0, high = Chunks.Count;
        while (low < high)
        {
            int mid = low + (high - low) / 2;
            var chunk = Chunks[mid];
            if (chunk.Offset + chunk.UncompressedLength <= offset)
                low = mid + 1;
            else
                high = mid;
        }
        return low;
    }
}

internal sealed class ChunkReader(DownloadChunk? download = null, int parallelism = 2,
    bool window = false, ReadPolicy? policy = null) : IDisposable
{
    public static ChunkReader Streaming(DownloadChunk? source = null, ReadPolicy? settings = null)
    {
        ThreadPool.GetMinThreads(out int workers, out int io);
        ThreadPool.SetMinThreads(Math.Max(32, workers), io);
        var options = settings ?? (source == null ? ReadPolicy.EnvironmentSettings() : new ReadPolicy(ReadMode.Demand));
        var reader = new ChunkReader(source, options.Transfers ?? 16, true, options);
        if (source == null)
        {
            reader.AdjustBudget();
            reader.monitor = new Timer(_ => reader.AdjustBudget(), null, TimeSpan.FromSeconds(3), TimeSpan.FromSeconds(3));
        }
        return reader;
    }

    private const int MiB = 1024 * 1024;
    private long budget = 32 * MiB;
    private Timer? monitor;

    [StructLayout(LayoutKind.Sequential)]
    private struct MemoryStatus
    {
        public uint Size, Load;
        public ulong Total, Available, PageTotal, PageAvailable, VirtualTotal, VirtualAvailable, Extended;
    }

    [DllImport("kernel32.dll")]
    private static extern bool GlobalMemoryStatusEx(ref MemoryStatus status);

    internal static int TargetMiB(ulong availableMiB) =>
        (int)Math.Clamp(((long)availableMiB - 4096) * 4 / 5, 32, 8192);

    private void AdjustBudget()
    {
        var status = new MemoryStatus { Size = (uint)Marshal.SizeOf<MemoryStatus>() };
        if (!GlobalMemoryStatusEx(ref status)) return;
        lock (sync)
        {
            if (closed) return;
            // Count reclaimable decoded buffers once. Otherwise filling the window
            // shrinks its own target even when no other program needs the memory.
            long target = (long)TargetMiB((status.Available + (ulong)allocated) / MiB) * MiB;
            if (status.Available < 2048UL * MiB) target = Math.Min(target, Math.Max(32 * MiB, allocated / 2));
            target = Math.Min(target, (long)options.RamMiB * MiB);
            pressure = status.Available < 3072UL * MiB;
            if (target < budget || target >= budget + 128 * MiB || budget == 32 * MiB) budget = target;
            while (allocated + workspace > budget && cached.Count > 0) Evict();
            Dispatch();
        }
    }
    private readonly object sync = new();
    private readonly ReadPolicy options = policy ?? new(ReadMode.Demand);
    private readonly TransferLimit limit = new(parallelism, window && policy?.Transfers == null);
    internal ReadMetrics Metrics { get; } = new();
    private readonly Dictionary<DepotFile, AccessPattern> patterns = [];
    private Transitions? transitions;
    private readonly HashSet<ChunkData> unused = [];
    private readonly LinkedList<Transfer> demand = new(), guesses = new();
    private long workspace;
    private int busy;
    private bool pressure;
    private readonly LinkedList<(ChunkData Chunk, byte[] Data)> lru = new();
    private readonly LinkedList<(ChunkData Chunk, byte[] Data)> speculative = new();
    private readonly Dictionary<ChunkData, LinkedListNode<(ChunkData Chunk, byte[] Data)>> cached = new();
    private readonly Dictionary<DepotFile, (ulong End, long Length)> runs = new();
    private long allocated;
    private long reads, bytes, hits;
    private readonly HashSet<ChunkData> fetched = [], demanded = [];
    private long wire, repeated, required, elapsedFetch;
    private int peak, concurrent;
    private bool closed;
    internal long Allocated { get { lock (sync) return allocated; } }
    public string Statistics
    {
        get
        {
            lock (sync)
                return $"{reads:N0} reads, {bytes:N0} bytes returned, {hits:N0} RAM hits, {allocated / MiB}/{budget / MiB} MiB, " +
                    $"CDN {wire / MiB} MiB, distinct requested {required / MiB} MiB, repeat {repeated / MiB} MiB, " +
                    $"fetch {elapsedFetch / 1000.0:F1} worker seconds, peak {peak}/{limit.Current} transfers, scratch {workspace / MiB} MiB, {Metrics}, x64 LZMA {ChunkDecoder.Native}";
        }
    }

    private void Demand(ChunkData chunk)
    {
        Metrics.Requests++;
        if (demanded.Add(chunk)) required += chunk.CompressedLength;
    }
    internal Task WarmAsync(DepotFile file, int index) => CopyAsync(file, file.Chunks[index], 0, 0, 0, null);
    private readonly List<Task> warmups = [];
    private readonly CancellationTokenSource stop = new();
    internal long LookAhead => Math.Min(3072L * MiB, Interlocked.Read(ref budget) / 2);
    internal long PrepareLimit => Interlocked.Read(ref budget) * 3 / 4;
    internal void Replay(LaunchProfile profile, bool prepare = false)
    {
        lock (sync)
        {
            if (closed) return;
            warmups.Add(Task.Run(async () =>
            {
                try { await profile.ReplayAsync(this, stop.Token, prepare); }
                catch (OperationCanceledException) when (stop.IsCancellationRequested) { }
                catch (Exception e) { Console.Error.WriteLine($"Launch prefetch unavailable ({e.GetType().Name})."); }
            }));
        }
    }
    internal void StartWarmup(VolumeTree.Entry exe)
    {
        if (options.Mode != ReadMode.Legacy) return;
        lock (sync)
        {
            if (closed) return;
            warmups.RemoveAll(task => task.IsCompleted);
            if (warmups.Count >= 2) return;
            warmups.Add(Task.Run(async () =>
            {
                try
                {
                    var imports = StartupReads.WarmAsync(exe, this);
                    var icons = exe.Owner.AppId == 730 && exe.Name.Equals("cs2.exe", StringComparison.OrdinalIgnoreCase)
                        ? Cs2Assets.WarmAsync(exe.Owner, this) : Task.CompletedTask;
                    await Task.WhenAll(imports, icons);
                }
                catch (Exception ex) { Console.Error.WriteLine($"Startup prefetch unavailable ({ex.GetType().Name})."); }
            }));
        }
    }

    public async Task<int> ReadAsync(DepotFile file, ulong offset, int length, Action<byte[], int, int, int> copy)
    {
        ArgumentOutOfRangeException.ThrowIfNegative(length);
        if (offset >= file.Size || length == 0) return 0;
        long started = Stopwatch.GetTimestamp();
        int wanted = (int)Math.Min((ulong)length, file.Size - offset);
        int index = file.FindChunk(offset);
        int first = index;
        ulong original = offset;
        bool useful = false;
        if (window)
        {
            lock (sync)
            {
                ObjectDisposedException.ThrowIf(closed, this);
                var chunk = file.Chunks[first];
                useful = unused.Contains(chunk) || active.TryGetValue(chunk, out var transfer) && !transfer.Requested;
                if (offset + (uint)wanted <= chunk.Offset + chunk.UncompressedLength &&
                    cached.TryGetValue(chunk, out var node))
                {
                    Demand(chunk);
                    Touch(node);
                    copy(node.Value.Data, (int)(offset - chunk.Offset), 0, wanted);
                    Predict(file, original, wanted, first, first, useful, true);
                    return CompleteRead(wanted, started);
                }
            }
        }
        int written = 0;
        while (written < wanted)
        {
            List<Task>? batch = null;
            Task part;
            do
            {
                var chunk = file.Chunks[index++];
                int start = (int)(offset - chunk.Offset);
                int take = Math.Min((int)chunk.UncompressedLength - start, wanted - written);
                part = CopyAsync(file, chunk, start, written, take, copy);
                written += take;
                offset += (uint)take;
                if (batch != null || window && written < wanted) (batch ??= []).Add(part);
            } while (window && written < wanted && batch!.Count < parallelism);

            if (window && written == wanted)
                lock (sync) Predict(file, original, wanted, first, index - 1, useful, false);
            // Never return the native destination while another copy is active.
            await (batch == null ? part : Task.WhenAll(batch)).ConfigureAwait(false);
        }
        return CompleteRead(written, started);
    }

    private int CompleteRead(int count, long started)
    {
        Interlocked.Increment(ref reads);
        Interlocked.Add(ref bytes, count);
        Metrics.Reads.Record(started);
        return count;
    }

    private void Touch(LinkedListNode<(ChunkData Chunk, byte[] Data)> node)
    {
        node.List!.Remove(node);
        lru.AddLast(node);
        hits++;
        Metrics.Ready++;
        UsePrediction(node.Value.Chunk);
    }

    // A writeback comparison must never trigger network I/O or train prediction.
    internal bool MatchesCached(DepotFile file, ulong offset, ReadOnlySpan<byte> bytes)
    {
        lock (sync)
        {
            int i = file.FindChunk(offset);
            while (!bytes.IsEmpty)
            {
                if (i >= file.Chunks.Count) return false;
                var chunk = file.Chunks[i++];
                if (!cached.TryGetValue(chunk, out var node)) return false;
                int start = (int)(offset - chunk.Offset);
                int count = Math.Min(bytes.Length, node.Value.Data.Length - start);
                if (!bytes[..count].SequenceEqual(node.Value.Data.AsSpan(start, count))) return false;
                bytes = bytes[count..];
                offset += (uint)count;
            }
            return true;
        }
    }

    private void UsePrediction(ChunkData chunk)
    {
        if (!unused.Remove(chunk)) return;
        Metrics.Useful++;
        Metrics.UsedBytes += chunk.CompressedLength;
    }

    private void Predict(DepotFile file, ulong offset, int wanted, int first, int last, bool useful, bool hit)
    {
        if (closed || options.Mode == ReadMode.Demand || pressure) return;
        AccessPattern? state = null;
        int distance = 0;
        long stride = 0;
        if (options.Mode == ReadMode.Legacy)
        {
            long run = wanted;
            if (runs.TryGetValue(file, out var prior) && prior.End == offset)
            {
                run += prior.Length;
                distance = run switch { >= 4 * MiB => 10, >= 2 * MiB => 5, >= MiB => 2,
                    >= MiB / 2 => 1, _ => 0 };
            }
            // Cache-manager reads may skip pages it already holds. Continue
            // read-ahead across small forward gaps in an established stream.
            else if (prior.Length >= MiB / 2 && offset > prior.End && offset - prior.End <= 262144 &&
                wanted >= 65536)
            {
                run += prior.Length;
                distance = run >= 2 * MiB ? 4 : 1;
            }
            runs[file] = (offset + (uint)wanted, run);
            if (!hit && distance == 0 && (file.Name.EndsWith(".dll", StringComparison.OrdinalIgnoreCase)
                || file.Name.EndsWith(".exe", StringComparison.OrdinalIgnoreCase)
                || file.Name.EndsWith("_dir.vpk", StringComparison.OrdinalIgnoreCase))) distance = 4;
        }
        else
        {
            if (!patterns.TryGetValue(file, out state))
            {
                if (patterns.Count >= 2048) patterns.Remove(patterns.Keys.First());
                patterns.Add(file, state = new AccessPattern());
            }
            int generation = state.Generation;
            (distance, stride) = state.Observe(options.Mode, offset, wanted, first, last, useful);
            if (generation != state.Generation && guesses.Count != 0) DropQueued(file);
            if (options.Mode == ReadMode.Correlated)
            {
                transitions ??= new();
                var key = new Transitions.Key(file, last);
                transitions.Observe(key);
                for (int i = 1; distance == 0 && i <= 3 && guesses.Count < 16; i++)
                {
                    if (!transitions.TryNext(key, out var next)) break;
                    key = next;
                    var predicted = key.File.Chunks[key.Index];
                    if (!active.ContainsKey(predicted) && !cached.ContainsKey(predicted))
                        _ = PredictAsync(key.File, predicted, i);
                }
            }
        }
        for (int i = 1; i <= distance && guesses.Count < 16; i++)
        {
            int index = last + i;
            if (stride != 0)
            {
                if (stride < 0 && (ulong)(-stride) > offset / (uint)i ||
                    stride > 0 && (ulong)stride > (file.Size - 1 - offset) / (uint)i) break;
                index = file.FindChunk((ulong)((long)offset + stride * i));
            }
            if (index >= file.Chunks.Count) break;
            var chunk = file.Chunks[index];
            if (active.ContainsKey(chunk) || cached.ContainsKey(chunk)) continue;
            _ = PredictAsync(file, chunk, i);
        }
    }

    private async Task PredictAsync(DepotFile file, ChunkData chunk, int rank)
    {
        try { await CopyAsync(file, chunk, 0, 0, 0, null, rank); }
        catch (Exception) { /* A later demand can retry. */ }
    }

    private sealed class Transfer(DepotFile file, ChunkData chunk, int rank)
    {
        public readonly DepotFile File = file;
        public readonly ChunkData Chunk = chunk;
        public readonly int Rank = rank;
        public readonly TaskCompletionSource<bool> Granted = new(TaskCreationOptions.RunContinuationsAsynchronously);
        public readonly TaskCompletionSource<byte[]> Source = new(TaskCreationOptions.RunContinuationsAsynchronously);
        public LinkedListNode<Transfer>? Node;
        public int Users;
        public long Queued = Stopwatch.GetTimestamp();
        public bool Requested, Speculative;
        public byte[]? Buffer;
        public int Scratch;
    }

    private readonly Dictionary<ChunkData, Transfer> active = new();

    // All admission, promotion, cancellation and memory reservations happen
    // under sync. No network operation runs while holding this lock.
    private void Dispatch()
    {
        if (closed || pressure) DropQueued(null);
        while (busy < limit.Current)
        {
            var next = demand.First ?? guesses.First;
            if (next == null) return;
            var t = next.Value;
            if (!t.Requested && busy >= Math.Max(1, limit.Current - 2)) return;
            int size = (int)t.Chunk.UncompressedLength;
            // Allow room for pooled encrypted input and decryption scratch.
            int scratch = window && download == null ?
                2 * (int)System.Numerics.BitOperations.RoundUpToPowerOf2(t.Chunk.CompressedLength) : 0;
            long needed = size + scratch;
            if (window && allocated + workspace + needed > budget)
            {
                if (allocated - cachedBytes + workspace + needed > budget) return;
                while (allocated + workspace + needed > budget && cached.Count != 0)
                {
                    var q = Victims();
                    var victim = q.First!.Value;
                    if (victim.Data.Length == size && allocated + workspace + scratch <= budget)
                    {
                        RemoveVictim(q);
                        t.Buffer = victim.Data;
                        CryptographicOperations.ZeroMemory(t.Buffer);
                        break;
                    }
                    Evict();
                }
            }
            next.List!.Remove(next);
            t.Node = null;
            if (t.Buffer == null)
            {
                t.Buffer = new byte[size];
                allocated += size;
            }
            t.Scratch = scratch;
            workspace += scratch;
            busy++;
            t.Speculative = !t.Requested;
            if (t.Requested) Metrics.Queue.Record(t.Queued);
            t.Granted.SetResult(true);
        }
    }

    private long cachedBytes;
    private void DropQueued(DepotFile? file)
    {
        for (var node = guesses.First; node != null;)
        {
            var t = node.Value;
            node = node.Next;
            if (file != null && t.File != file) continue;
            guesses.Remove(t.Node!);
            t.Node = null;
            active.Remove(t.Chunk);
            Metrics.Canceled++;
            t.Granted.SetResult(false);
        }
    }

    private async Task CopyAsync(DepotFile file, ChunkData chunk, int start, int target, int length,
        Action<byte[], int, int, int>? copy, int rank = int.MaxValue)
    {
        Transfer t;
        bool owner;
        lock (sync)
        {
            ObjectDisposedException.ThrowIf(closed, this);
            if (copy != null) Demand(chunk);
            if (cached.TryGetValue(chunk, out var node))
            {
                if (copy != null)
                {
                    Touch(node);
                    copy(node.Value.Data, start, target, length);
                }
                return;
            }
            owner = !active.TryGetValue(chunk, out t!);
            if (owner)
            {
                t = new(file, chunk, rank) { Requested = copy != null };
                active.Add(chunk, t);
                if (t.Requested)
                {
                    Metrics.ChangeDemand(1);
                    t.Node = demand.AddLast(t);
                }
                else
                {
                    var after = guesses.First;
                    while (after != null && after.Value.Rank <= rank) after = after.Next;
                    t.Node = after == null ? guesses.AddLast(t) : guesses.AddBefore(after, t);
                }
            }
            else if (copy != null)
            {
                Metrics.Joins++;
                if (!t.Requested)
                {
                    Metrics.Promotions++;
                    Metrics.ChangeDemand(1);
                    t.Requested = true;
                    if (t.Node != null)
                    {
                        guesses.Remove(t.Node);
                        t.Queued = Stopwatch.GetTimestamp();
                        t.Node = demand.AddLast(t);
                    }
                }
            }
            else return;
            t.Users++;
            Dispatch();
        }

        if (owner)
        {
            if (!await t.Granted.Task.ConfigureAwait(false)) return;
            if (copy == null) await Task.Yield();
            long started = Stopwatch.GetTimestamp();
            bool success = false;
            lock (sync) peak = Math.Max(peak, ++concurrent);
            try
            {
                var fetch = file.Download ?? download ?? throw new InvalidOperationException("Missing depot source.");
                if (await fetch(chunk, t.Buffer!).ConfigureAwait(false) != t.Buffer!.Length)
                    throw new InvalidDataException("Short or oversized chunk.");
                lock (sync)
                {
                    wire += chunk.CompressedLength;
                    if (!fetched.Add(chunk)) repeated += chunk.CompressedLength;
                    if (t.Speculative)
                    {
                        Metrics.SpecCount++;
                        Metrics.SpecBytes += chunk.CompressedLength;
                        unused.Add(chunk);
                    }
                }
                success = true;
                t.Source.SetResult(t.Buffer);
            }
            catch (Exception ex) { t.Source.SetException(ex); }
            finally
            {
                lock (sync)
                {
                    concurrent--;
                    Metrics.Fetch.Record(started);
                    elapsedFetch += (long)Stopwatch.GetElapsedTime(started).TotalMilliseconds;
                    limit.Complete(started, (int)chunk.CompressedLength,
                        busy >= limit.Current - (demand.Count == 0 ? 2 : 0), pressure, success);
                    workspace -= t.Scratch;
                    busy--;
                    Dispatch();
                }
            }
        }

        byte[]? result = null;
        try
        {
            result = await t.Source.Task.ConfigureAwait(false);
            copy?.Invoke(result, start, target, length);
        }
        finally
        {
            lock (sync)
            {
                if (--t.Users == 0)
                {
                    active.Remove(chunk);
                    if (t.Requested)
                    {
                        Metrics.ChangeDemand(-1);
                        UsePrediction(chunk);
                    }
                    if (result != null && window && !closed && allocated + workspace <= budget)
                    {
                        cached.Add(chunk, (t.Requested ? lru : speculative).AddLast((chunk, result)));
                        cachedBytes += result.Length;
                    }
                    else
                    {
                        unused.Remove(chunk);
                        Clear(t.Buffer!);
                    }
                    Dispatch();
                    if (closed) Monitor.PulseAll(sync);
                }
            }
        }
    }

    private void Clear(byte[] data)
    {
        CryptographicOperations.ZeroMemory(data);
        allocated -= data.Length;
    }

    // Keep a small runway for active streams. Unused predictions otherwise
    // leave the window before bytes that have actually been read.
    private LinkedList<(ChunkData Chunk, byte[] Data)> Victims() =>
        lru.Count == 0 || speculative.Count > Math.Min(32, cached.Count / 8) ? speculative : lru;

    private void RemoveVictim(LinkedList<(ChunkData Chunk, byte[] Data)> queue)
    {
        var entry = queue.First!.Value;
        cached.Remove(entry.Chunk);
        unused.Remove(entry.Chunk);
        cachedBytes -= entry.Data.Length;
        queue.RemoveFirst();
    }

    private void Evict()
    {
        var queue = Victims();
        Clear(queue.First!.Value.Data);
        RemoveVictim(queue);
    }

    public void Dispose()
    {
        monitor?.Dispose();
        stop.Cancel();
        Task[] running;
        lock (sync)
        {
            closed = true;
            DropQueued(null);
            running = warmups.ToArray();
            while (cached.Count > 0) Evict();
            while (active.Count > 0) Monitor.Wait(sync);
            runs.Clear();
            patterns.Clear();
            transitions = null;
            demanded.Clear();
            fetched.Clear();
        }
        Task.WhenAll(running).GetAwaiter().GetResult();
    }
}
