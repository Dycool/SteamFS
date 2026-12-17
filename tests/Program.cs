using System.Diagnostics;
using Fsp;
using SteamFS;
using SteamKit2;
using static SteamKit2.DepotManifest;

static void Assert(bool condition, string message)
{
    if (!condition) throw new Exception(message);
}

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
gate.SetResult();
await Task.WhenAll(reads).WaitAsync(TimeSpan.FromSeconds(5));
Assert(downloads == 3, "Duplicate in-flight download");
Console.WriteLine("PASS coalescing and concurrency bound");

if (args is [string drive] && drive.Length == 2 && char.IsAsciiLetter(drive[0]) && drive[1] == ':')
    TestDrive(drive.ToUpperInvariant());
else if (args.Length != 0)
    throw new ArgumentException("Supply an unused drive letter such as S:");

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
    var reader = new ChunkReader((c, buffer) =>
        Task.FromResult(RandomAccess.Read(handle, buffer.AsSpan(0, (int)c.UncompressedLength), (long)c.Offset)));
    using var host = new FileSystemHost(new DepotVolume(manifest, reader));
    Assert(host.Mount(drive, null, true, 0) >= 0, "Mount failed");
    try
    {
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
