using System.Diagnostics;
using Fsp;
using SteamFS;
using SteamKit2;
using static SteamKit2.DepotManifest;

if (args is ["bench"] or ["bench", _] or ["parallel", _])
{
    await ReaderBench.Run(args.ElementAtOrDefault(1), args[0] == "parallel");
    return;
}

if (args is ["cs2", ..])
{
    try { await Cs2Comparison.RunAsync(args); }
    catch (Exception ex)
    {
        Console.Error.WriteLine($"FAIL {ex.Message}");
        Environment.ExitCode = 1;
    }
    return;
}

static void Assert(bool condition, string message)
{
    if (!condition) throw new Exception(message);
}

DecoderTests.Run();

var routes = new CdnRoutes(4);
int[] lanes = Enumerable.Range(0, 4).Select(_ => routes.Acquire()).ToArray();
Assert(lanes.Distinct().Count() == 4, "New connections did not spread across hosts");
foreach (int lane in lanes) routes.Release(lane, 786432, lane == 2 ? 15 : 60, true);
int fast = routes.Acquire();
Assert(fast == 2, "Single read missed the fastest host");
routes.Release(fast, 786432, 20, false);
int fallback = routes.Acquire();
Assert(fallback != fast, "Failed host retained priority");
routes.Release(fallback, 786432, 60, true);
int recovered = 0;
for (int i = 0; i < 512; i++)
{
    int lane = routes.Acquire();
    if (lane == fast) recovered++;
    routes.Release(lane, 786432, lane == fast ? 15 : 60, true);
}
Assert(recovered > 350, "Recovered host did not regain priority");
Console.WriteLine("PASS CDN concurrency, latency selection, failure and recovery");

var sessionPath = Path.Combine(Path.GetTempPath(), $"steamfs-test-{Guid.NewGuid():N}.bin");
var store = new SessionStore(sessionPath);
try
{
    Assert(store.Load() == null, "Unexpected test session");
    store.Save(new SteamLogin("test-account", "dummy-refresh-token"));
    Assert(!System.Text.Encoding.UTF8.GetString(File.ReadAllBytes(sessionPath)).Contains("dummy-refresh-token"),
        "Unprotected session");
    Assert(store.Load() is { Account: "test-account", Token: "dummy-refresh-token" }, "Session round trip");
    store.Save(new SteamLogin("other", "replacement"));
    Assert(store.Load()?.Token == "replacement", "Session replacement");
    File.WriteAllBytes(sessionPath, [1, 2, 3]);
    try { store.Load(); throw new Exception("Corrupt session accepted"); }
    catch (InvalidDataException) { }
}
finally { store.Forget(); }
Assert(!File.Exists(sessionPath), "Test session still present");
Console.WriteLine("PASS Windows session encryption, replacement, corruption and logout");

static ChunkData Chunk(ulong offset, uint size) => new(new byte[20], 0, offset, size, size);

static Task<int> Fill(ChunkData chunk, byte[] buffer)
{
    for (uint i = 0; i < chunk.UncompressedLength; i++)
        buffer[i] = (byte)((chunk.Offset + i) % 251);
    return Task.FromResult((int)chunk.UncompressedLength);
}

static async Task Check(ChunkReader reader, DepotFile file, ulong offset, int length)
{
    byte[] result = new byte[length];
    int count = await reader.ReadAsync(file, offset, length, (data, start, target, take) =>
        Array.Copy(data, start, result, target, take));
    int expected = offset >= file.Size ? 0 : (int)Math.Min(file.Size - offset, (ulong)length);
    Assert(count == expected, "Wrong read length");
    for (int i = 0; i < count; i++)
        Assert(result[i] == (offset + (uint)i) % 251, "Wrong data");
}

var requests = new List<ulong>();
byte[]? lastBuffer = null;
var reader = new ChunkReader((chunk, data) =>
{
    lastBuffer = data;
    requests.Add(chunk.Offset);
    return Fill(chunk, data);
});
var file = new DepotFile(new FileData { TotalSize = 17, Chunks = [Chunk(12, 5), Chunk(0, 3), Chunk(3, 9)] });
await Check(reader, file, 0, 0);
await Check(reader, file, 17, 7);
await Check(reader, file, ulong.MaxValue, 7);
await Check(reader, new DepotFile(new FileData()), 0, 1);
Assert(requests.Count == 0, "Empty reads touched the CDN");
await Check(reader, file, 3, 9);
Assert(lastBuffer!.All(b => b == 0), "Data retained");
await Check(reader, file, 4, 1);
await Check(reader, file, 2, 20);
Assert(requests.SequenceEqual(new ulong[] { 3, 3, 0, 3, 12 }), "Unexpected chunks or caching");
Console.WriteLine("PASS boundaries, no prefetch, no retained content, short reads and EOF");

const uint mib = 1024 * 1024;
var large = new DepotFile(new FileData
{
    TotalSize = 8192UL * mib,
    Chunks = Enumerable.Range(0, 8192).Select(i => Chunk((ulong)i * mib, mib)).ToList()
});
requests.Clear();
await Check(reader, large, large.Size - 12, 100);
Assert(requests.SequenceEqual(new[] { large.Size - mib }), "Large seek fetched extra chunks");
Console.WriteLine("PASS seek past 4 GiB");

foreach (var chunks in new ChunkData[][] { [Chunk(1, 2)], [Chunk(0, 3), Chunk(2, 1)], [Chunk(0, 2)], [Chunk(0, 0)] })
{
    try
    {
        _ = new DepotFile(new FileData { TotalSize = 3, Chunks = [.. chunks] });
        throw new Exception("Invalid map accepted");
    }
    catch (InvalidDataException) { }
}
int attempt = 0;
var faulty = new ChunkReader((chunk, data) =>
{
    lastBuffer = data;
    data[0] = 123;
    return ++attempt == 1 ? Task.FromResult(1) : Fill(chunk, data);
}, 1);
try
{
    await Check(faulty, file, 1, 1);
    throw new Exception("Short chunk accepted");
}
catch (InvalidDataException) { }
Assert(faulty.Metrics.Waiting == 0, "Failed transfer retained a pending demand");
Assert(lastBuffer![0] == 0, "Failed transfer retained content");
await Check(faulty, file, 1, 1).WaitAsync(TimeSpan.FromSeconds(2));
Console.WriteLine("PASS invalid manifest, short transfer, cleanup and retry");

var gate = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
int downloads = 0;
var concurrent = new ChunkReader(async (chunk, data) =>
{
    Interlocked.Increment(ref downloads);
    await gate.Task;
    return await Fill(chunk, data);
});
var reads = new ulong[] { 0UL, 1, 3, 5, 12, 13 }.Select(pos => Check(concurrent, file, pos, 1)).ToArray();
Assert(downloads == 2, "Unbounded concurrent transfers");
Assert(concurrent.Metrics.Waiting == 3, "Wait counters must include queued chunks and coalesce duplicates");
gate.SetResult();
await Task.WhenAll(reads).WaitAsync(TimeSpan.FromSeconds(5));
Assert(concurrent.Metrics.Waiting == 0, "Completed demand still pending");
Assert(downloads == 3, "Duplicate in-flight download");
Console.WriteLine("PASS coalescing and concurrency bound");

// Only one speculative slot at depth three. A later real read must bypass
// queued predictions and a seek should withdraw the rest, never that reader.
var release = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
var touched = new System.Collections.Concurrent.ConcurrentDictionary<ulong, int>();
var small = new DepotFile(new FileData { TotalSize = 1024,
    Chunks = Enumerable.Range(0, 64).Select(i => Chunk((ulong)i * 16, 16)).ToList() });
using (var scheduled = ChunkReader.Streaming(async (c, data) =>
{
    touched.AddOrUpdate(c.Offset, 1, (_, old) => old + 1);
    if (c.Offset == 32) await release.Task.WaitAsync(TimeSpan.FromSeconds(4));
    return await Fill(c, data);
}, new(ReadMode.Fixed, 32, 3)))
{
    await Check(scheduled, small, 0, 1);
    await Check(scheduled, small, 16, 1);
    await Check(scheduled, small, 80, 1).WaitAsync(TimeSpan.FromSeconds(2));
    Assert(scheduled.Metrics.Promotions == 1 && scheduled.Metrics.Canceled == 2, "Prediction promotion or cancellation");
    var pendingRead = Check(scheduled, small, 32, 1);
    await Check(scheduled, small, 900, 1).WaitAsync(TimeSpan.FromSeconds(2));
    Assert(scheduled.Metrics.Waiting == 1, "Promoted transfer missing from pending demand");
    release.SetResult();
    await pendingRead;
    Assert(touched[32] == 1 && !touched.ContainsKey(48) && !touched.ContainsKey(64), "Duplicate or stale download");
}
Console.WriteLine("PASS queued and in-flight promotion, reserved capacity, seek cancellation");

var unequal = new DepotFile(new FileData { TotalSize = 1024, Chunks =
    [Chunk(0, 30), Chunk(30, 66), Chunk(96, 95), Chunk(191, 55), Chunk(246, 21), Chunk(267, 757)] });
var strideTarget = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
using (var strided = ChunkReader.Streaming((c, data) =>
{
    if (c.Offset == 246) strideTarget.TrySetResult();
    return Fill(c, data);
}, new(ReadMode.Adaptive)))
{
    foreach (var pos in new ulong[] { 0, 64, 128, 192 }) await Check(strided, unequal, pos, 4);
    await strideTarget.Task.WaitAsync(TimeSpan.FromSeconds(2));
    await Check(strided, unequal, 256, 20);
}
Console.WriteLine("PASS byte strides across unequal chunks");
var transitions = new Transitions();
var origin = new Transitions.Key(small, 3);
var successor = new Transitions.Key(unequal, 5);
transitions.Observe(origin);
transitions.Observe(successor);
Assert(!transitions.TryNext(origin, out _), "Single observation triggered speculation");
transitions.Observe(origin);
transitions.Observe(successor);
Assert(transitions.TryNext(origin, out var nextPart) && nextPart == successor, "Cross-file correlation");
transitions.Observe(origin);
transitions.Observe(new(small, 9));
Assert(!transitions.TryNext(origin, out _), "Misprediction retained confidence");
Console.WriteLine("PASS transient cross-file correlation and misprediction");

var buffers = new List<byte[]>();
var window = ChunkReader.Streaming((chunk, data) =>
{
    Assert(data[0] == 0, "Previous contents survived buffer reuse");
    buffers.Add(data);
    data[0] = 9;
    return Task.FromResult(data.Length);
});
for (int i = 0; i < 40; i++)
{
    await window.ReadAsync(large, (ulong)i * mib, 1, (_, _, _, _) => { });
    Assert(window.Allocated <= 32 * mib, "Window overflow");
}
await window.ReadAsync(large, 39 * mib, 1, (a, _, _, _) => Assert(a[0] == 9, "Wrong cached byte"));
Assert(buffers.Count == 40 && buffers.Distinct().Count() == 32, "Cache miss or excess allocation");
window.Dispose();
Assert(window.Allocated == 0 && buffers.All(b => b[0] == 0), "Data survived dispose");
Console.WriteLine("PASS window bound, cache hit, eviction and unmount cleanup");
int requestedChunks = 0;
using (var priority = ChunkReader.Streaming((chunk, data) =>
{
    Interlocked.Increment(ref requestedChunks);
    return Task.FromResult(data.Length);
}))
{
    await priority.ReadAsync(large, 0, 1, (_, _, _, _) => { });
    for (int i = 1; i <= 40; i++) await priority.WarmAsync(large, i);
    await priority.ReadAsync(large, 0, 1, (_, _, _, _) => { });
    Assert(requestedChunks == 41 && priority.Allocated <= 32 * mib, "Speculation evicted demand");
}
Console.WriteLine("PASS demand retention under speculative pressure");
Assert(ChunkReader.TargetMiB(512) == 32 && ChunkReader.TargetMiB(6144) == 1638 &&
    ChunkReader.TargetMiB(32768) == 8192, "Available memory budget");
var binary = File.ReadAllBytes(Path.Combine(Environment.SystemDirectory, "cmd.exe"));
var module = new DepotFile(new FileData { FileName = "cmd.exe", TotalSize = (uint)binary.Length,
    Chunks = [Chunk(0, (uint)binary.Length)] }, (_, buffer) =>
{
    binary.CopyTo(buffer, 0);
    return Task.FromResult(binary.Length);
});
using (var peReader = ChunkReader.Streaming(Fill))
{
    var imports = await StartupReads.Imports(module, peReader);
    Assert(imports.Any(s => s.EndsWith(".dll", StringComparison.OrdinalIgnoreCase)), "No PE imports found");
}
Console.WriteLine("PASS adaptive budget and Windows executable imports");

await TestLaunchProfile();

static async Task TestLaunchProfile()
{
    var dir = Directory.CreateTempSubdirectory("SteamFS-profile-").FullName;
    var exe = new DepotFile(new FileData { FileName = "game.exe", FileHash = new byte[20],
        TotalSize = 1, Chunks = [Chunk(0, 1)] });
    var assets = new DepotFile(new FileData { FileName = "map.dat", FileHash = Enumerable.Repeat((byte)2, 20).ToArray(),
        TotalSize = 8192, Chunks = Enumerable.Range(0, 8).Select(i => Chunk((ulong)i * 1024, 1024)).ToList() });
    LaunchProfile Load(string build = "1") => new(dir, 123, build, [exe, assets]);
    var file = Path.Combine(dir, "123.launch");
    try
    {
        using var training = ChunkReader.Streaming(Fill);
        var first = Load();
        first.Record(assets, 0, 50, training);
        first.Record(exe, 0, 1, training);
        first.Record(assets, 2047, 2050, training);
        first.Record(assets, 2047, 2050, training);
        await training.WarmAsync(assets, 7);
        first.Save();
        Assert(new FileInfo(file).Length == 36 + 5 * 24, "Unexpected profile metadata");
        Assert(Load("2").Count == 0, "Old launch plan reused after update");
        var next = Load();
        Assert(next.Count == 5, "Missed a chunk or recorded speculation");
        var prefetched = new TaskCompletionSource<ulong>(TaskCreationOptions.RunContinuationsAsynchronously);
        using var playback = ChunkReader.Streaming((chunk, data) =>
        {
            prefetched.TrySetResult(chunk.Offset);
            return Fill(chunk, data);
        });
        next.Record(exe, 0, 1, playback);
        Assert(!prefetched.Task.IsCompleted, "Icon probe replayed launch");
        next.Record(assets, 1024, 3072, playback);
        Assert(await prefetched.Task.WaitAsync(TimeSpan.FromSeconds(3)) == 4096, "Wrong prediction");
        await Check(playback, assets, 4096, 32);
        int prepared = 0;
        using var prior = ChunkReader.Streaming((chunk, data) =>
        {
            Interlocked.Increment(ref prepared);
            return Fill(chunk, data);
        });
        await Load().ReplayAsync(prior, CancellationToken.None, prepare: true);
        await Check(prior, assets, 2047, 2050);
        Assert(prepared == 5, "Prepared ranges were fetched again");
        File.WriteAllBytes(file, [1, 2]);
        Assert(Load().Count == 0, "Truncated profile accepted");
        Console.WriteLine("PASS launch metadata, replay, build isolation, icon probe and truncation");
    }
    finally
    {
        File.Delete(file);
        Directory.Delete(dir);
    }
}

var game = new Game(12, "A: Study/Edition");
Assert(game.Folder == "A_ Study_Edition [12]", "Unsafe game folder");
int loaded = 0;
var library = VolumeTree.Library([game, game with { Id = 13 }], id =>
{
    loaded++;
    Assert(id == 12, "Wrong app");
    var earlier = new DepotManifest { CreationTime = DateTime.UtcNow, Files = [new FileData { FileName = "same" }] };
    var later = new DepotManifest { CreationTime = DateTime.UtcNow, Files =
        [new FileData { FileName = "SAME", TotalSize = 3, Chunks = [Chunk(0, 3)] }] };
    return Task.FromResult<List<MountedDepot>>([new(earlier, Fill), new(later, Fill)]);
});
var folder = @"\" + game.Folder;
Assert(library.Root.Children!.Count == 2 && library.Find(folder + @"\Files") != null, "Catalog");
Assert(library.Find(folder + @"\Play via Steam.url")!.Shortcut!.SequenceEqual(game.Shortcut), "Launch link");
Assert(loaded == 0, "Opening catalog loaded manifests");
Assert(library.Find(folder + @"\files\same")!.Info.FileSize == 3, "Depot precedence");
Assert(library.Find(folder + @"\Files\SAME") != null && loaded == 1, "Duplicate game load");
var config = new KeyValue("config");
var spec = new KeyValue("123");
spec.Children.Add(config);
Assert(Game.IsWindowsBaseDepot(spec), "Common depot missing");
config.Children.Add(new KeyValue("oslist", "linux,macos"));
Assert(!Game.IsWindowsBaseDepot(spec), "Non-Windows depot selected");
Console.WriteLine("PASS library names, lazy resolution, launch links, Windows filtering and depot order");

if (args is [string drive] && drive.Length == 2 && char.IsAsciiLetter(drive[0]) && drive[1] == ':')
{
    TestDrive(drive.ToUpperInvariant());
    TestChanges(drive.ToUpperInvariant());
}
else if (args.Length != 0)
    throw new ArgumentException("Supply an unused drive letter such as S:");

static void TestChanges(string drive)
{
    string db = Path.Combine(Path.GetTempPath(), "SteamFS-test-" + Guid.NewGuid().ToString("N"));
    var file = new FileData { FileName = "base.bin", FileHash = new byte[20], TotalSize = 17, Chunks = [Chunk(0, 17)] };
    var manifest = new DepotManifest { Files = [file], CreationTime = DateTime.UtcNow };
    var game = new Game(777, "Example");
    string root = drive + @"\" + game.Folder + @"\Files\";
    for (int pass = 0; pass < 2; pass++)
    {
        using var store = new Overlay(db);
        using var reader = ChunkReader.Streaming(Fill);
        var tree = VolumeTree.Library([game], _ => Task.FromResult<List<MountedDepot>>([new(manifest, Fill)]), store);
        using var host = new FileSystemHost(new DepotVolume(tree, reader));
        Assert(host.Mount(drive, null, false, 0) >= 0, "Mount failed");
        try
        {
            if (pass == 0)
            {
                Directory.CreateDirectory(root + "cfg");
                File.WriteAllText(root + @"cfg\save", "old");
                File.WriteAllText(root + @"cfg\temp", "new");
                File.Move(root + @"cfg\temp", root + @"cfg\save", true);
                File.AppendAllText(root + @"cfg\save", "!");
                File.WriteAllText(root + @"cfg\Other", "first");
                File.WriteAllText(root + @"cfg\replacement", "second");
                File.Move(root + @"cfg\replacement", root + @"cfg\OTHER", true);
                File.WriteAllText(root + "gone", "delete");
                File.Delete(root + "gone");
                using var original = File.Open(root + "base.bin", FileMode.Open, FileAccess.Read, FileShare.ReadWrite);
                byte[] before = new byte[17];
                Assert(RandomAccess.Read(original.SafeFileHandle, before, 0) == 17 && before[6] == 6, "Clean read");
                using var output = File.Open(root + "base.bin", FileMode.Open, FileAccess.Write, FileShare.ReadWrite);
                output.Position = 5;
                output.Write([41, 42, 43]);
                output.Position = 6;
                output.WriteByte(80);
                output.SetLength(10);
                output.SetLength(12);
                output.Flush(true);
                Assert(RandomAccess.Read(original.SafeFileHandle, before, 0) == 12 && before[6] == 80 &&
                    before[11] == 0, "Stale cached handle after write and truncate");
            }
            Assert(File.ReadAllText(root + @"cfg\save") == "new!", "Save replace");
            Assert(File.ReadAllText(root + @"cfg\other") == "second", "Case-insensitive save replace");
            Assert(!File.Exists(root + "gone") && !File.Exists(root + @"cfg\temp"), "Delete/rename");
            Assert(File.ReadAllBytes(root + "base.bin").SequenceEqual(new byte[] {0,1,2,3,4,41,80,43,8,9,0,0}), "Overlay read");
        }
        finally { host.Unmount(); }
        Assert(store.Ranges(game.Id, "base.bin", 0, 17).Sum(r => r.Data.Length) == 3,
            "Stored data beyond actual writes");
    }
    using (var store = new Overlay(db))
    {
        file.FileHash[0] = 1;
        var changed = VolumeTree.FromDepots(@"\Files", [new(manifest, Fill)]);
        changed.AppId = game.Id;
        try { changed.Attach(store); throw new Exception("Stale base accepted"); }
        catch (IOException ex) when (ex.Message.Contains("Base file changed")) { }
        Assert(store.Ranges(game.Id, "base.bin", 0, 17).Sum(r => r.Data.Length) == 3,
            "Base conflict damaged existing edits");
    }
    Console.WriteLine("PASS persistent overlay, atomic replacement, append, delete, overwrite and truncate");
}

static void TestDrive(string drive)
{
    string root = drive + @"\";
    Assert(!Directory.GetLogicalDrives().Contains(root, StringComparer.OrdinalIgnoreCase), "Drive in use");
    // A fixed exit code avoids depending on localized help files beside the executable.
    var source = Path.Combine(Environment.SystemDirectory, "cmd.exe");
    using var handle = File.OpenHandle(source, FileMode.Open, FileAccess.Read, FileShare.Read);
    uint size = checked((uint)RandomAccess.GetLength(handle));
    var exe = new FileData { FileName = @"bin\cmd.exe", TotalSize = size, Chunks = [Chunk(0, size)] };
    var manifest = new DepotManifest { Files = [exe, new FileData { FileName = "empty" }], CreationTime = DateTime.UtcNow };
    var reader = new ChunkReader();
    var depot = new MountedDepot(manifest, (c, buffer) =>
        Task.FromResult(RandomAccess.Read(handle, buffer.AsSpan(0, (int)c.UncompressedLength), (long)c.Offset)));
    var game = new Game(123, "Test");
    int calls = 0;
    var tree = VolumeTree.Library([game], _ =>
    {
        calls++;
        return Task.FromResult<List<MountedDepot>>([depot]);
    });
    using var host = new FileSystemHost(new DepotVolume(tree, reader));
    Assert(host.Mount(drive, null, false, 0) >= 0, "Mount failed");
    try
    {
        string title = Path.Combine(root, game.Folder);
        Assert(Directory.GetDirectories(root).Single() == title, "Missing game");
        Assert(File.ReadAllText(Path.Combine(title, "Play via Steam.url")) ==
            "[InternetShortcut]\r\nURL=steam://rungameid/123\r\n", "Incorrect Steam URL");
        Assert(calls == 0, "Catalog access loaded game files");
        root = title + @"\Files\";
        Assert(Directory.GetFileSystemEntries(root).Length == 2 && calls == 1, "Lazy directory load");
        string path = root + @"BIN\CMD.EXE";
        Assert(Directory.GetFiles(root + "bin", "*.exe").Length == 1, "Directory lookup");
        Assert(File.ReadAllBytes(root + "empty").Length == 0, "Empty file");
        Assert(new FileInfo(path).Length == size, "Case-insensitive metadata");
        try
        {
            using var writable = File.OpenWrite(path);
            throw new Exception("Write access granted");
        }
        catch (UnauthorizedAccessException) { }
        catch (IOException) { }
        using var process = Process.Start(new ProcessStartInfo(path, "/d /c exit 37")
        {
            UseShellExecute = false, CreateNoWindow = true
        })!;
        Assert(process.WaitForExit(10000) && process.ExitCode == 37, "Executable load failed");
        Console.WriteLine($"PASS directory, metadata, read-only and executable launch. {reader.Statistics}");
    }
    finally { host.Unmount(); }
}
