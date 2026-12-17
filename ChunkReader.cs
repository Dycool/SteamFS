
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
    bool window = false) : IDisposable
{
    public static ChunkReader Streaming(DownloadChunk? source = null)
    {
        ThreadPool.GetMinThreads(out int workers, out int io);
        ThreadPool.SetMinThreads(Math.Max(32, workers), io);
        var reader = new ChunkReader(source, 16, true);
        if (source == null)
            reader.monitor = new Timer(_ => reader.AdjustBudget(), null, TimeSpan.Zero, TimeSpan.FromSeconds(3));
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
        lock (pending)
        {
            if (closed) return;
            // Count reclaimable decoded buffers once. Otherwise filling the window
            // shrinks its own target even when no other program needs the memory.
            long target = (long)TargetMiB((status.Available + (ulong)allocated) / MiB) * MiB;
            if (status.Available < 2048UL * MiB) target = Math.Min(target, Math.Max(32 * MiB, allocated / 2));
            if (target < budget || target >= budget + 128 * MiB) budget = target;
            while (allocated > budget && cached.Count > 0) Evict();
            NotifyCapacity();
        }
    }
    private readonly SemaphoreSlim slots = new(parallelism, parallelism);
    private readonly Dictionary<ChunkData, Task> pending = new();
    private readonly LinkedList<(ChunkData Chunk, byte[] Data)> lru = new();
    private readonly LinkedList<(ChunkData Chunk, byte[] Data)> speculative = new();
    private readonly Dictionary<ChunkData, LinkedListNode<(ChunkData Chunk, byte[] Data)>> cached = new();
    private readonly Dictionary<DepotFile, (ulong End, long Length)> runs = new();
    private long allocated;
    private int ahead;
    private TaskCompletionSource capacity = new(TaskCreationOptions.RunContinuationsAsynchronously);
    private long reads, bytes, hits;
    private readonly HashSet<ChunkData> fetched = [], demanded = [];
    private long wire, repeated, required, elapsedFetch;
    private int peak, concurrent;
    private bool closed;
    internal long Allocated { get { lock (pending) return allocated; } }
    public string Statistics
    {
        get
        {
            lock (pending)
                return $"{reads:N0} reads, {bytes:N0} bytes returned, {hits:N0} RAM hits, {allocated / MiB}/{budget / MiB} MiB, " +
                    $"CDN {wire / MiB} MiB, distinct requested {required / MiB} MiB, repeat {repeated / MiB} MiB, " +
                    $"fetch {elapsedFetch / 1000.0:F1} worker seconds, peak {peak} transfers";
        }
    }

    private void Demand(ChunkData chunk)
    {
        if (demanded.Add(chunk)) required += chunk.CompressedLength;
    }
    internal Task WarmAsync(DepotFile file, int index) => CopyAsync(file, file.Chunks[index], 0, 0, 0, null);
    private readonly List<Task> warmups = [];
    private readonly CancellationTokenSource stop = new();
    internal long LookAhead => Math.Min(3072L * MiB, Interlocked.Read(ref budget) / 2);
    internal long PrepareLimit => Interlocked.Read(ref budget) * 3 / 4;
    internal void Replay(LaunchProfile profile, bool prepare = false)
    {
        lock (pending)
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
        lock (pending)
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
        int wanted = (int)Math.Min((ulong)length, file.Size - offset);
        int index = file.FindChunk(offset);
        int distance = 0;
        if (window)
        {
            var chunk = file.Chunks[index];
            lock (pending)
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
                if (offset + (uint)wanted <= chunk.Offset + chunk.UncompressedLength &&
                    cached.TryGetValue(chunk, out var node))
                {
                    node.List!.Remove(node);
                    lru.AddLast(node);
                    Demand(chunk);
                    hits++;
                    copy(node.Value.Data, (int)(offset - chunk.Offset), 0, wanted);
                    Interlocked.Increment(ref reads);
                    Interlocked.Add(ref bytes, wanted);
                    if (distance > 0) Prefetch(file, index + 1, distance);
                    return wanted;
                }
            }
        }
        int written = 0;

        while (written < wanted)
        {
            var batch = new List<Task>();
            do
            {
                var chunk = file.Chunks[index++];
                int start = (int)(offset - chunk.Offset);
                int take = Math.Min((int)chunk.UncompressedLength - start, wanted - written);
                batch.Add(CopyAsync(file, chunk, start, written, take, copy));
                written += take;
                offset += (uint)take;
            } while (window && written < wanted && batch.Count < parallelism);

            // Never return the native destination to WinFsp while another copy is active.
            if (window && written == wanted)
            {
                if (distance > 0) Prefetch(file, index, distance);
                else if (file.Name.EndsWith(".dll", StringComparison.OrdinalIgnoreCase)
                    || file.Name.EndsWith(".exe", StringComparison.OrdinalIgnoreCase)
                    || file.Name.EndsWith("_dir.vpk", StringComparison.OrdinalIgnoreCase))
                    Prefetch(file, index, 4);
            }
            await Task.WhenAll(batch).ConfigureAwait(false);
        }
        Interlocked.Increment(ref reads);
        Interlocked.Add(ref bytes, written);
        return written;
    }

    private sealed class Transfer
    {
        public readonly TaskCompletionSource<byte[]> Source = new(TaskCreationOptions.RunContinuationsAsynchronously);
        public int Users;
        public bool Requested;
    }

    private readonly Dictionary<ChunkData, Transfer> active = new();

    private async Task CopyAsync(DepotFile file, ChunkData chunk, int start, int target, int length,
        Action<byte[], int, int, int>? copy)
    {
        Transfer transfer;
        bool owner;
        lock (pending)
        {
            ObjectDisposedException.ThrowIf(closed, this);
            if (copy != null) Demand(chunk);
            if (cached.TryGetValue(chunk, out var node))
            {
                node.List!.Remove(node);
                lru.AddLast(node);
                copy?.Invoke(node.Value.Data, start, target, length);
                hits++;
                return;
            }
            owner = !active.TryGetValue(chunk, out transfer!);
            if (owner) active.Add(chunk, transfer = new Transfer());
            transfer.Users++;
            transfer.Requested |= copy != null;
        }
        if (owner)
        {
            await slots.WaitAsync().ConfigureAwait(false);
            byte[]? data = null;
            try
            {
                int size = (int)chunk.UncompressedLength;
                data = await AllocateAsync(size).ConfigureAwait(false);
                var fetch = file.Download ?? download ?? throw new InvalidOperationException("Missing depot source.");
                long started = Environment.TickCount64;
                lock (pending) peak = Math.Max(peak, ++concurrent);
                try
                {
                    if (await fetch(chunk, data).ConfigureAwait(false) != size)
                        throw new InvalidDataException("Short or oversized chunk.");
                    lock (pending)
                    {
                        wire += chunk.CompressedLength;
                        if (!fetched.Add(chunk)) repeated += chunk.CompressedLength;
                    }
                }
                finally
                {
                    lock (pending)
                    {
                        concurrent--;
                        elapsedFetch += Environment.TickCount64 - started;
                    }
                }
                transfer.Source.SetResult(data);
            }
            catch (Exception ex)
            {
                if (data != null) lock (pending) { Clear(data); NotifyCapacity(); }
                transfer.Source.SetException(ex);
            }
        }

        byte[]? result = null;
        try
        {
            result = await transfer.Source.Task.ConfigureAwait(false);
            copy?.Invoke(result, start, target, length);
        }
        finally
        {
            lock (pending)
            {
                if (--transfer.Users == 0)
                {
                    active.Remove(chunk);
                    if (result != null)
                    {
                        if (window && !closed)
                            cached.Add(chunk, (transfer.Requested ? lru : speculative).AddLast((chunk, result)));
                        else Clear(result);
                        NotifyCapacity();
                    }
                    slots.Release();
                }
            }
        }
    }

    private void Prefetch(DepotFile file, int index, int distance = 10)
    {
        lock (pending)
        {
            for (int i = index; !closed && ahead < 10 && i < Math.Min(index + distance, file.Chunks.Count); i++)
            {
                var chunk = file.Chunks[i];
                if (cached.ContainsKey(chunk) || active.ContainsKey(chunk) || pending.ContainsKey(chunk)) continue;
                ahead++;
                pending[chunk] = Task.Run(async () =>
                {
                    try { await CopyAsync(file, chunk, 0, 0, 0, null); }
                    catch (Exception) { /* A demand read can retry a speculative failure. */ }
                    finally { lock (pending) { pending.Remove(chunk); ahead--; } }
                });
            }
        }
    }

    private async Task<byte[]> AllocateAsync(int size)
    {
        while (true)
        {
            Task wait;
            lock (pending)
            {
                while (window && allocated + size > budget && cached.Count > 0)
                {
                    var queue = Victims();
                    if (queue.First!.Value.Data.Length == size && allocated <= budget)
                    {
                        var victim = queue.First.Value;
                        cached.Remove(victim.Chunk);
                        queue.RemoveFirst();
                        CryptographicOperations.ZeroMemory(victim.Data);
                        return victim.Data;
                    }
                    Evict();
                }
                if (!window || allocated + size <= budget)
                {
                    var data = new byte[size];
                    allocated += size;
                    return data;
                }
                // Large chunks can fill the budget before all transfer slots are used.
                wait = capacity.Task;
            }
            await wait.ConfigureAwait(false);
        }
    }

    private void NotifyCapacity()
    {
        capacity.TrySetResult();
        capacity = new(TaskCreationOptions.RunContinuationsAsynchronously);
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

    private void Evict()
    {
        var queue = Victims();
        var entry = queue.First!.Value;
        cached.Remove(entry.Chunk);
        queue.RemoveFirst();
        Clear(entry.Data);
    }

    public void Dispose()
    {
        monitor?.Dispose();
        stop.Cancel();
        Task[] running;
        lock (pending)
        {
            closed = true;
            running = pending.Values.ToArray();
            while (cached.Count > 0) Evict();
            runs.Clear();
            demanded.Clear();
            fetched.Clear();
        }
        Task.WhenAll(running).GetAwaiter().GetResult();
        Task.WhenAll(warmups).GetAwaiter().GetResult();
    }
}
