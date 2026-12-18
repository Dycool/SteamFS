using Fsp;
using SteamFS;
using SteamKit2;
using System.Diagnostics;
using static SteamKit2.DepotManifest;

internal static class ReaderBench
{
    internal static async Task Run(string? drive, bool parallelOnly = false)
    {
        const int block = 65536;
        var data = new FileData
        {
            FileName = "data.bin", TotalSize = 1024 * block,
            Chunks = Enumerable.Range(0, 1024).Select(i =>
                new ChunkData(new byte[20], 0, (ulong)i * block, block, block)).ToList()
        };
        var file = new DepotFile(data);
        var random = new Random(847);
        int[] randomOrder = Enumerable.Range(0, 1024).OrderBy(_ => random.Next()).Take(48).ToArray();
        int delay = 10;
        async Task<int> Fetch(ChunkData c, byte[] bytes)
        {
            await Task.Delay(delay);
            Array.Fill(bytes, (byte)(c.Offset / block % 251));
            return bytes.Length;
        }

        static async Task Read(ChunkReader reader, DepotFile file, int i)
        {
            byte[] result = new byte[4096];
            int n = await reader.ReadAsync(file, (ulong)i * block + 8192, result.Length,
                (a, s, t, count) => Array.Copy(a, s, result, t, count));
            if (n != result.Length || result.Any(b => b != (byte)(i % 251))) throw new IOException("Wrong bytes");
        }

        var traces = new Dictionary<string, int[]>
        {
            ["sequential"] = Enumerable.Range(0, 48).ToArray(),
            ["stride"] = Enumerable.Range(0, 48).Select(i => i * 7).ToArray(),
            ["random"] = randomOrder,
            ["seek"] = Enumerable.Range(0, 48).Select(i => (i / 8) * 112 + i % 8).ToArray()
        };
        foreach (var delayMs in parallelOnly ? Array.Empty<int>() : new[] { 5, 20 })
        {
            delay = delayMs;
            foreach (var (name, trace) in traces)
            foreach (var mode in new[] { ReadMode.Demand, ReadMode.Fixed, ReadMode.Sequential, ReadMode.Adaptive })
            {
                List<double> samples = [];
                long useful = 0, spec = 0;
                for (int rep = 0; rep < 3; rep++)
                {
                    var r = ChunkReader.Streaming(Fetch, new(mode, 32));
                    using (r)
                    {
                        var watch = Stopwatch.StartNew();
                        foreach (int i in trace) await Read(r, file, i);
                        samples.Add(watch.Elapsed.TotalMilliseconds);
                    }
                    useful += r.Metrics.Useful;
                    spec += r.Metrics.SpecCount;
                }
                samples.Sort();
                Console.WriteLine($"{delayMs} ms {name} {mode}: {samples[1]:F1} ms, useful {useful}/{spec}");
            }
        }

        if (drive == null) return;
        if (drive.Length != 2 || !char.IsAsciiLetter(drive[0]) || drive[1] != ':' ||
            Directory.GetLogicalDrives().Contains(drive + @"\", StringComparer.OrdinalIgnoreCase))
            throw new IOException("Specify a free drive letter.");
        delay = 20;
        var manifest = new DepotManifest { CreationTime = DateTime.UtcNow,
            Files = Enumerable.Range(0, 12).Select(i => new FileData
            {
                FileName = $"data{i}.bin", TotalSize = data.TotalSize,
                Chunks = data.Chunks.Select(c => new ChunkData(new byte[20], 0, c.Offset, block, block)).ToList()
            }).ToList() };
        for (int rep = 0; rep < 3; rep++)
        foreach (var path in new[] { "Direct", "OneHandle", "Blocking", "ManyHandles", "ManyFiles" })
        {
            bool mounted = path != "Direct";
            using var reader = ChunkReader.Streaming(Fetch, new(ReadMode.Demand, 32, 12));
            var tree = VolumeTree.FromDepots(@"\", [new(manifest, Fetch)]);
            using var host = new FileSystemHost(new DepotVolume(tree, reader));
            if (mounted && host.Mount(drive, null, false, 0) < 0) throw new IOException("Mount failed");
            try
            {
                using var handles = new Handles();
                for (int i = 0; mounted && i < (path is "OneHandle" or "Blocking" ? 1 : 12); i++)
                    handles.Add(File.OpenHandle(drive + $@"\data{(path == "ManyFiles" ? i : 0)}.bin", FileMode.Open,
                        FileAccess.Read, FileShare.Read, FileOptions.Asynchronous | FileOptions.RandomAccess));
                var clock = Stopwatch.StartNew();
                await Parallel.ForEachAsync(Enumerable.Range(0, 12), new ParallelOptions { MaxDegreeOfParallelism = 12 },
                    async (worker, ct) =>
                    {
                        for (int j = worker; j < randomOrder.Length; j += 12)
                        {
                            int i = randomOrder[j];
                            if (!mounted) await Read(reader, file, i);
                            else
                            {
                                byte[] b = new byte[4096];
                                int n = path == "Blocking"
                                    ? RandomAccess.Read(handles[0], b, i * block + 8192)
                                    : await RandomAccess.ReadAsync(handles[worker % handles.Count], b, i * block + 8192, ct);
                                if (n != b.Length || b.Any(x => x != (byte)(i % 251))) throw new IOException("Bad data");
                            }
                        }
                    });
                Console.WriteLine($"{path} {clock.Elapsed.TotalMilliseconds:F1} ms {reader.Statistics}");
            }
            finally { if (mounted) host.Unmount(); }
        }
    }

    private sealed class Handles : List<Microsoft.Win32.SafeHandles.SafeFileHandle>, IDisposable
    {
        public void Dispose() { foreach (var h in this) h.Dispose(); }
    }
}
