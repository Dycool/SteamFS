using System.Security.Cryptography;
using System.Text;

namespace SteamFS;

// Record only the first Windows request for each manifest chunk. Cached reads
// count too. Speculation never trains the next run.
internal sealed class LaunchProfile
{
    internal readonly record struct Part(DepotFile File, int Index);
    private const int Limit = 16384;
    private readonly string path;
    private readonly byte[] version;
    private readonly List<Part> observed = [];
    private readonly HashSet<Part> seen = [];
    private readonly List<Part> plan = [];
    private string? exe;
    private long started, lastRead, consumed;
    private bool running;
    internal int Count => plan.Count;

    internal LaunchProfile(string directory, uint app, string build, IEnumerable<DepotFile> files)
    {
        path = Path.Combine(directory, $"{app}.launch");
        version = SHA256.HashData(Encoding.UTF8.GetBytes("SteamFS1:" + build));
        if (!File.Exists(path)) return;
        try
        {
            using var input = new BinaryReader(File.OpenRead(path));
            if (!input.ReadBytes(32).SequenceEqual(version)) return;
            var count = input.ReadInt32();
            if (count is < 1 or > Limit || input.BaseStream.Length != 36 + 24 * count) return;
            var byHash = files.DistinctBy(f => f.Hash).ToDictionary(f => f.Hash);
            var valid = new List<Part>();
            for (int i = 0; i < count; i++)
            {
                string hash = Convert.ToHexString(input.ReadBytes(20));
                int index = input.ReadInt32();
                if (!byHash.TryGetValue(hash, out var file) || (uint)index >= file.Chunks.Count) return;
                valid.Add(new(file, index));
            }
            plan = valid;
            Console.WriteLine($"App {app}: {plan.Count} launch hints available.");
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine("Cannot read launch hints. Using ordinary reads.");
        }
    }

    internal void Record(DepotFile file, ulong offset, uint length, ChunkReader reader)
    {
        if (file.Hash.Length != 40 || offset >= file.Size || length == 0) return;
        lock (seen)
        {
            long now = Environment.TickCount64;
            if (exe == null)
            {
                if (!file.Name.EndsWith(".exe", StringComparison.OrdinalIgnoreCase)) return;
                exe = file.Hash;
                started = now;
            }
            if (now - started > 300000 || observed.Count >= Limit) return;
            lastRead = now;
            ulong end = offset + Math.Min(file.Size - offset, length);
            for (int i = file.FindChunk(offset); i < file.Chunks.Count && file.Chunks[i].Offset < end; i++)
            {
                var part = new Part(file, i);
                if (!seen.Add(part)) continue;
                observed.Add(part);
                consumed += file.Chunks[i].UncompressedLength;
                if (observed.Count == Limit) break;
            }
            // Do not start a large download when Explorer just extracts an icon.
            if (!running && plan.Count != 0 && plan[0].File.Hash == exe && observed.Count >= 4 &&
                file.Hash != exe)
            {
                running = true;
                reader.Replay(this);
            }
        }
    }

    internal void Prepare(ChunkReader reader)
    {
        lock (seen)
        {
            if (running || plan.Count == 0) return;
            running = true;
            reader.Replay(this, true);
        }
    }

    internal async Task ReplayAsync(ChunkReader reader, CancellationToken stop, bool prepare = false)
    {
        long issued = 0;
        var clock = System.Diagnostics.Stopwatch.StartNew();
        int ready = 0;
        await Parallel.ForEachAsync(plan, new ParallelOptions { MaxDegreeOfParallelism = 13, CancellationToken = stop },
            async (part, token) =>
            {
                long through = Interlocked.Add(ref issued, part.File.Chunks[part.Index].UncompressedLength);
                if (prepare && through > reader.PrepareLimit) return;
                while (!prepare && through > Interlocked.Read(ref consumed) + reader.LookAhead)
                {
                    if (Environment.TickCount64 - Interlocked.Read(ref lastRead) > 10000) return;
                    await Task.Delay(25, token);
                }
                lock (seen) if (seen.Contains(part)) return;
                try
                {
                    await reader.WarmAsync(part.File, part.Index);
                    Interlocked.Increment(ref ready);
                }
                catch (Exception) when (!token.IsCancellationRequested) { /* Retry on demand. */ }
            });
        Console.WriteLine($"Prefetched {ready} of {plan.Count} launch hints in {clock.Elapsed.TotalSeconds:F1} s.");
    }

    // Called after WinFsp has stopped dispatching. Keep a complete profile
    // through short or cancelled launches. Never write files from the depot.
    internal void Save()
    {
        if (observed.Count < Math.Max(4, plan.Count * 9 / 10)) return;
        string temp = path + ".tmp";
        try
        {
            Directory.CreateDirectory(Path.GetDirectoryName(path)!);
            using (var output = new BinaryWriter(File.Create(temp)))
            {
                output.Write(version);
                output.Write(observed.Count);
                foreach (var part in observed)
                {
                    output.Write(Convert.FromHexString(part.File.Hash));
                    output.Write(part.Index);
                }
                output.Flush();
                ((FileStream)output.BaseStream).Flush(true);
            }
            File.Move(temp, path, true);
            Console.WriteLine($"Saved {observed.Count} launch hints.");
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine("Cannot save launch hints. Game writes are stored separately.");
        }
    }
}
