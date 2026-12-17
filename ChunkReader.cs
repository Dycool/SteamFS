
using System.Security.Cryptography;
using static SteamKit2.DepotManifest;

namespace SteamFS;

// The manifest owns this list. Sort and validate once, then never mutate it while mounted.
internal sealed class DepotFile
{
    public ulong Size { get; }
    public IReadOnlyList<ChunkData> Chunks { get; }

    public DownloadChunk? Download { get; }

    public DepotFile(FileData data, DownloadChunk? download = null)
    {
        Download = download;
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
    public static ChunkReader Streaming(DownloadChunk? source = null) => new(source, 16, true);
    private const int Budget = 32 * 1024 * 1024;
    private readonly SemaphoreSlim slots = new(parallelism, parallelism);
    private readonly Dictionary<ChunkData, Task> pending = new();
    private readonly LinkedList<(ChunkData Chunk, byte[] Data)> lru = new();
    private readonly Dictionary<ChunkData, LinkedListNode<(ChunkData Chunk, byte[] Data)>> cached = new();
    private readonly Dictionary<DepotFile, ulong> previousEnd = new();
    private int allocated, ahead;
    private TaskCompletionSource capacity = new(TaskCreationOptions.RunContinuationsAsynchronously);
    private long reads, bytes, hits;
    private bool closed;
    internal int Allocated { get { lock (pending) return allocated; } }
    public string Statistics => $"{reads:N0} reads, {bytes:N0} bytes returned, {hits:N0} RAM hits";

    public async Task<int> ReadAsync(DepotFile file, ulong offset, int length, Action<byte[], int, int, int> copy)
    {
        ArgumentOutOfRangeException.ThrowIfNegative(length);
        if (offset >= file.Size || length == 0) return 0;
        int wanted = (int)Math.Min((ulong)length, file.Size - offset);
        int index = file.FindChunk(offset);
        int written = 0;
        bool sequential = false;
        if (window)
        {
            lock (pending)
            {
                sequential = previousEnd.TryGetValue(file, out var end) && end == offset;
                previousEnd[file] = offset + (uint)wanted;
            }
        }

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
            if (sequential && written == wanted) Prefetch(file, index);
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
            if (cached.TryGetValue(chunk, out var node))
            {
                lru.Remove(node);
                lru.AddLast(node);
                copy?.Invoke(node.Value.Data, start, target, length);
                hits++;
                return;
            }
            owner = !active.TryGetValue(chunk, out transfer!);
            if (owner) active.Add(chunk, transfer = new Transfer());
            transfer.Users++;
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
                if (await fetch(chunk, data).ConfigureAwait(false) != size)
                    throw new InvalidDataException("Short or oversized chunk.");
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
                        if (window && !closed) cached.Add(chunk, lru.AddLast((chunk, result)));
                        else Clear(result);
                        NotifyCapacity();
                    }
                    slots.Release();
                }
            }
        }
    }

    private void Prefetch(DepotFile file, int index)
    {
        lock (pending)
        {
            for (int i = index; !closed && ahead < 14 && i < Math.Min(index + 14, file.Chunks.Count); i++)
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
                while (window && allocated + size > Budget && lru.Count > 0) Evict();
                if (!window || allocated + size <= Budget)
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

    private void Evict()
    {
        var entry = lru.First!.Value;
        cached.Remove(entry.Chunk);
        lru.RemoveFirst();
        Clear(entry.Data);
    }

    public void Dispose()
    {
        Task[] running;
        lock (pending)
        {
            closed = true;
            running = pending.Values.ToArray();
            while (lru.Count > 0) Evict();
            previousEnd.Clear();
        }
        Task.WhenAll(running).GetAwaiter().GetResult();
    }
}
