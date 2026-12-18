using System.Diagnostics;
using System.IO.MemoryMappedFiles;
using Fsp;
using Microsoft.Win32;
using SteamFS;
using SteamKit2;

internal static class Cs2Comparison
{
    private const uint AppId = 730, DepotId = 2347770;
    private static readonly string[] Paths =
    [
        @"game\csgo\pak01_000.vpk",
        @"game\csgo\pak01_dir.vpk",
        @"game\csgo\maps\de_dust2.vpk",
        @"game\core\pak01_000.vpk"
    ];

    public static async Task RunAsync(string[] args)
    {
        if (args.Length is < 2 or > 3 || args[1].Length != 2 || !char.IsAsciiLetter(args[1][0]) || args[1][1] != ':')
            throw new ArgumentException("Usage: dotnet run --project tests -- cs2 S: [path-to-appmanifest_730.acf]");
        string drive = args[1].ToUpperInvariant();
        string root = drive + @"\";
        if (Directory.GetLogicalDrives().Contains(root, StringComparer.OrdinalIgnoreCase))
            throw new IOException("Drive already in use.");
        string acf = args.Length == 3 ? Path.GetFullPath(args[2]) : FindInstall();
        var state = ReadState(acf);
        string folder = state["installdir"].Value ?? throw new InvalidDataException("Missing install directory.");
        if (folder != Path.GetFileName(folder) || folder is "." or ".." or "")
            throw new InvalidDataException("Invalid install directory.");
        string local = Path.Combine(Path.GetDirectoryName(acf)!, "common", folder);
        string build = state["buildid"].Value ?? throw new InvalidDataException("Missing CS2 build number.");
        ulong installed = state["InstalledDepots"][DepotId.ToString()]["manifest"].AsUnsignedLong();
        Console.WriteLine($"CS2 build {build}, installed depot {DepotId}, manifest {installed}.");

        using var session = new SteamSession();
        await session.ConnectAsync(false);
        var depot = await session.OpenAsync(AppId, DepotId);
        if (depot.Manifest.ManifestGID != installed)
            throw new InvalidDataException("Installed and live manifest IDs differ. No byte comparison made.");

        using var reader = ChunkReader.Streaming();
        var tree = VolumeTree.FromDepots(@"\", [depot]);
        using var host = new FileSystemHost(new DepotVolume(tree, reader));
        int status = host.Mount(drive, null, false, 0);
        if (status < 0) throw new IOException($"WinFsp mount failed (0x{status:X8}).");
        var samples = new List<(int Bytes, double Local, double Remote)>();
        try
        {
            foreach (string path in Paths)
            {
                var file = tree.Find(@"\" + path)?.File ?? throw new FileNotFoundException($"Missing in depot: {path}");
                Compare(local, root, path, file, samples);
                if (path.EndsWith("de_dust2.vpk"))
                {
                    await RandomTest(local, root, path, file);
                    StreamTest(local, root, path);
                }
            }
            CompareIcons(local, root);
            var after = ReadState(acf);
            if (after["buildid"].AsString() != build ||
                after["InstalledDepots"][DepotId.ToString()]["manifest"].AsUnsignedLong() != installed)
                throw new IOException("CS2 updated during comparison. Discard these measurements.");
            Console.WriteLine($"PASS {samples.Count} matched ranges, {samples.Sum(s => s.Bytes)} bytes across {Paths.Length} VPK files.");
            Console.WriteLine($"Read time excluding opens: local {samples.Sum(s => s.Local):F3} ms, SteamFS {samples.Sum(s => s.Remote):F3} ms.");
        }
        finally
        {
            host.Unmount();
            Console.WriteLine($"Unmounted. WinFsp: {reader.Statistics}.");
        }
    }

    private static void CompareIcons(string local, string root)
    {
        var icons = Cs2Assets.Icons(File.ReadAllBytes(Path.Combine(root, @"game\csgo\pak01_dir.vpk")));
        if (icons.Count == 0) throw new InvalidDataException("No CS2 HUD icons found.");
        long total = 0;
        foreach (var group in icons.GroupBy(icon => icon.Path))
        {
            using var disk = Open(Path.Combine(local, group.Key));
            using var remote = Open(Path.Combine(root, group.Key));
            foreach (var icon in group.OrderBy(icon => icon.Offset))
            {
                if (icon.Length > 16 * 1024 * 1024) throw new InvalidDataException("Unexpected icon size.");
                byte[] a = new byte[icon.Length], b = new byte[a.Length];
                disk.Position = remote.Position = icon.Offset;
                disk.ReadExactly(a);
                remote.ReadExactly(b);
                if (!a.AsSpan().SequenceEqual(b)) throw new InvalidDataException($"Icon mismatch in {group.Key} at {icon.Offset}.");
                total += a.Length;
            }
        }
        Console.WriteLine($"PASS {icons.Count} CS2 archived HUD/UI icon ranges, {total} bytes.");
    }

    private static async Task RandomTest(string local, string root, string path, DepotFile file)
    {
        using var disk = Open(Path.Combine(local, path));
        // A synchronous Windows handle serializes even explicit-offset reads.
        using var remote = new FileStream(Path.Combine(root, path), FileMode.Open, FileAccess.Read,
            FileShare.ReadWrite | FileShare.Delete, 1, FileOptions.RandomAccess | FileOptions.Asynchronous);
        // Fetch handles once. Re-entering FileStream.SafeFileHandle flushes
        // stream state and can introduce waits unrelated to RandomAccess.
        var handle = remote.SafeFileHandle;
        var reference = disk.SafeFileHandle;
        var rng = new Random(730);
        var chunks = file.Chunks.Where(c => c.UncompressedLength >= 65536)
            .OrderBy(_ => rng.Next()).Take(96).ToArray();
        foreach (var (name, depth, start) in new[] { ("serial", 1, 0), ("parallel", 12, 32), ("repeat", 1, 32) })
        {
            double[] ms = new double[32];
            var elapsed = Stopwatch.StartNew();
            Parallel.For(0, 32, new ParallelOptions { MaxDegreeOfParallelism = depth }, i =>
            {
                var chunk = chunks[start + i];
                long offset = (long)chunk.Offset + (name == "repeat" ? 32768 : 16384);
                byte[] a = new byte[4096], b = new byte[4096];
                if (RandomAccess.Read(reference, a, offset) != a.Length) throw new EndOfStreamException();
                long t = Stopwatch.GetTimestamp();
                int n = RandomAccess.Read(handle, b, offset);
                ms[i] = Stopwatch.GetElapsedTime(t).TotalMilliseconds;
                if (n != a.Length || !a.AsSpan().SequenceEqual(b)) throw new InvalidDataException($"Mismatch at {offset}");
            });
            Array.Sort(ms);
            Console.WriteLine($"PASS {name} 32 random 4 KiB: median {ms[16]:F2} ms, p95 {ms[30]:F2} ms, total {elapsed.Elapsed.TotalMilliseconds:F1} ms");
        }
        var offsets = chunks.Skip(64).Select(c => (long)c.Offset + 16384).ToArray();
        if (offsets.Length != 32) throw new InvalidDataException("Too few distinct chunks.");
        using var direct = ChunkReader.Streaming(settings: new(ReadMode.Demand, 32, 12));
        var expected = new byte[32][];
        foreach (var source in new[] { "local", "mounted", "reader" })
        {
            double[] ms = new double[32];
            var elapsed = Stopwatch.StartNew();
            await Parallel.ForEachAsync(Enumerable.Range(0, 32), new ParallelOptions { MaxDegreeOfParallelism = 12 },
                async (i, ct) =>
                {
                    byte[] data = new byte[4096];
                    long t = Stopwatch.GetTimestamp();
                    int n = source switch
                    {
                        "local" => RandomAccess.Read(reference, data, offsets[i]),
                        "mounted" => await RandomAccess.ReadAsync(handle, data, offsets[i], ct),
                        _ => await direct.ReadAsync(file, (ulong)offsets[i], data.Length,
                            (a, s, dest, length) => Array.Copy(a, s, data, dest, length))
                    };
                    ms[i] = Stopwatch.GetElapsedTime(t).TotalMilliseconds;
                    if (source == "local") expected[i] = data;
                    if (n != data.Length || !data.AsSpan().SequenceEqual(expected[i])) throw new IOException("Parallel mismatch");
                });
            Array.Sort(ms);
            Console.WriteLine($"PASS {source} same 32 offsets: p50 {ms[15]:F2} ms p95 {ms[30]:F2} ms p99 {ms[31]:F2} ms total {elapsed.Elapsed.TotalMilliseconds:F1} ms");
        }
    }

    private static void StreamTest(string local, string root, string path)
    {
        using var disk = Open(Path.Combine(local, path));
        using var remote = Open(Path.Combine(root, path));
        const int size = 64 * 1024 * 1024;
        byte[] a = new byte[128 * 1024], b = new byte[a.Length];
        disk.Position = remote.Position = 8 * 1024 * 1024;
        var clock = Stopwatch.StartNew();
        for (int i = 0; i < size; i += a.Length)
        {
            disk.ReadExactly(a);
            remote.ReadExactly(b);
            if (!a.AsSpan().SequenceEqual(b)) throw new InvalidDataException($"Streaming mismatch at block {i}.");
        }
        Console.WriteLine($"PASS 64 MiB sequential comparison: {64 / clock.Elapsed.TotalSeconds:F2} MiB/s (logical, includes local comparison).");
    }

    private static string FindInstall()
    {
        string steam = Registry.GetValue(@"HKEY_CURRENT_USER\Software\Valve\Steam", "SteamPath", null) as string
            ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFilesX86), "Steam");
        var libraries = KeyValue.LoadAsText(Path.Combine(steam, "steamapps", "libraryfolders.vdf"));
        var paths = libraries?.Children.Select(c => c["path"].Value).OfType<string>() ?? [];
        foreach (var library in paths.Prepend(steam))
        {
            string candidate = Path.Combine(library, "steamapps", "appmanifest_730.acf");
            if (File.Exists(candidate)) return candidate;
        }
        throw new FileNotFoundException("Cannot locate CS2. Supply the path to appmanifest_730.acf.");
    }

    private static KeyValue ReadState(string path)
    {
        var state = KeyValue.LoadAsText(path);
        if (state == null || state["appid"].AsUnsignedInteger() != AppId || state["StateFlags"].AsUnsignedInteger() != 4)
            throw new InvalidDataException("Expected a fully installed, idle CS2 build.");
        return state;
    }

    private static FileStream Open(string path) =>
        new(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete, 1, FileOptions.RandomAccess);

    private static void Compare(string localRoot, string remoteRoot, string path, DepotFile file,
        List<(int Bytes, double Local, double Remote)> samples)
    {
        long start = Stopwatch.GetTimestamp();
        using var local = Open(Path.Combine(localRoot, path));
        double localOpen = Stopwatch.GetElapsedTime(start).TotalMilliseconds;
        start = Stopwatch.GetTimestamp();
        using var remote = Open(Path.Combine(remoteRoot, path));
        double remoteOpen = Stopwatch.GetElapsedTime(start).TotalMilliseconds;
        Console.WriteLine($"{path} ({file.Size} bytes) open local {localOpen:F3} ms, SteamFS {remoteOpen:F3} ms.");
        if (local.Length != remote.Length || (ulong)local.Length != file.Size || file.Chunks.Count < 2)
            throw new InvalidDataException($"Size mismatch or no internal chunk boundary in {path}.");

        var mid = file.Chunks[file.Chunks.Count / 2];
        long boundary = (long)mid.Offset;
        long interior = boundary + mid.UncompressedLength / 2;
        Sample("header", 0, 4096);
        Sample("interior", interior, 4096);
        Sample("boundary", boundary - 2048, 4096);
        Sample("mapped", local.Length / 3, 65536, mapped: true);
        Sample("tail", local.Length - 137, 4096);
        Sample("EOF", local.Length, 4096);

        void Sample(string label, long offset, int length, bool mapped = false)
        {
            var a = new byte[length];
            var b = new byte[length];
            var (n, localMs) = Read(local, a, offset, mapped);
            var (m, remoteMs) = Read(remote, b, offset, mapped);
            if (n != Math.Min(length, local.Length - offset) || m != n)
                throw new InvalidDataException($"Unexpected byte count at {path}+{offset}: local {n}, SteamFS {m}.");
            if (!a.AsSpan(0, n).SequenceEqual(b.AsSpan(0, n)))
            {
                int i = 0;
                while (a[i] == b[i]) i++;
                throw new InvalidDataException($"Byte mismatch at {path}+{offset + i}.");
            }
            samples.Add((n, localMs, remoteMs));
            Console.WriteLine($"  {label,-8} offset {offset,10}, {n,5} bytes, local {localMs,8:F3} ms, SteamFS {remoteMs,9:F3} ms");
        }
    }

    private static (int, double) Read(FileStream stream, byte[] buffer, long offset, bool mapped)
    {
        long start = Stopwatch.GetTimestamp();
        int n;
        if (mapped)
        {
            using var map = MemoryMappedFile.CreateFromFile(stream, null, 0, MemoryMappedFileAccess.Read,
                HandleInheritability.None, true);
            using var view = map.CreateViewStream(offset, buffer.Length, MemoryMappedFileAccess.Read);
            view.ReadExactly(buffer);
            n = buffer.Length;
        }
        else
        {
            stream.Position = offset;
            n = stream.ReadAtLeast(buffer, buffer.Length, throwOnEndOfStream: false);
        }
        return (n, Stopwatch.GetElapsedTime(start).TotalMilliseconds);
    }
}
