using System.Collections.Concurrent;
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

internal sealed class ChunkReader(DownloadChunk? download = null, int parallelism = 2)
{
    private readonly SemaphoreSlim slots = new(parallelism, parallelism);
    private readonly ConcurrentStack<byte[]> buffers = new();
    // Keys are the manifest's stable chunk objects. Readers share only overlapping work.
    private sealed class Transfer(Func<Task<byte[]>> load)
    {
        public readonly Lazy<Task<byte[]>> Data = new(load);
        public int Users;
    }

    private readonly Dictionary<ChunkData, Transfer> active = new();
    private long reads, bytes;

    public string Statistics => $"{reads:N0} reads, {bytes:N0} bytes returned";

    public async Task<int> ReadAsync(DepotFile file, ulong offset, int length, Action<byte[], int, int, int> copy)
    {
        ArgumentOutOfRangeException.ThrowIfNegative(length);
        if (offset >= file.Size || length == 0) return 0;
        int wanted = (int)Math.Min((ulong)length, file.Size - offset);
        int index = file.FindChunk(offset);
        int written = 0;
        while (written < wanted)
        {
            var chunk = file.Chunks[index++];
            int start = (int)(offset - chunk.Offset);
            int take = Math.Min((int)chunk.UncompressedLength - start, wanted - written);
            Transfer transfer;
            lock (active)
            {
                if (!active.TryGetValue(chunk, out transfer!))
                    active.Add(chunk, transfer = new Transfer(() => LoadAsync(chunk,
                        file.Download ?? download ?? throw new InvalidOperationException("Missing depot source."))));
                transfer.Users++;
            }

            byte[]? data = null;
            try
            {
                data = await transfer.Data.Value.ConfigureAwait(false);
                copy(data, start, written, take);
            }
            finally
            {
                bool last;
                lock (active)
                {
                    last = --transfer.Users == 0;
                    if (last) active.Remove(chunk);
                }
                if (last && data != null) Release(data, chunk);
            }
            written += take;
            offset += (uint)take;
        }
        Interlocked.Increment(ref reads);
        Interlocked.Add(ref bytes, written);
        return written;
    }

    private async Task<byte[]> LoadAsync(ChunkData chunk, DownloadChunk fetch)
    {
        await slots.WaitAsync().ConfigureAwait(false);
        int size = (int)chunk.UncompressedLength;
        if (!buffers.TryPop(out var scratch) || scratch.Length < size)
            scratch = new byte[Math.Max(size, 1024 * 1024)];
        try
        {
            if (await fetch(chunk, scratch).ConfigureAwait(false) != size)
                throw new InvalidDataException("Short or oversized chunk.");
            return scratch;
        }
        catch
        {
            Release(scratch, chunk);
            throw;
        }
    }

    private void Release(byte[] scratch, ChunkData chunk)
    {
        CryptographicOperations.ZeroMemory(scratch.AsSpan(0, (int)chunk.UncompressedLength));
        buffers.Push(scratch);
        slots.Release();
    }
}
