using System.Diagnostics;
using System.IO.MemoryMappedFiles;
using System.Security.Cryptography;
using Fsp;
using SteamFS;
using SteamKit2;

Console.WriteLine("WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos");
Console.WriteLine("https://github.com/winfsp/winfsp");

bool qr = args.Length == 5 && args[4] == "--qr";
if ((args.Length != 4 && !qr) || args[0] is not ("mount" or "check")
    || !uint.TryParse(args[1], out uint appId) || !uint.TryParse(args[2], out uint depotId)
    || args[3].Length != 2 || !char.IsAsciiLetter(args[3][0]) || args[3][1] != ':')
{
    Console.Error.WriteLine("Usage: SteamFS <mount|check> <app-id> <depot-id> <drive:> [--qr]");
    return 2;
}

var drive = args[3].ToUpperInvariant();
var root = drive + @"\";
if (Directory.GetLogicalDrives().Contains(root, StringComparer.OrdinalIgnoreCase))
{
    Console.Error.WriteLine($"{drive} is already in use.");
    return 2;
}

try
{
    using var depot = new SteamDepot(appId, depotId);
    var manifest = await depot.ConnectAsync(qr);
    var reader = new ChunkReader(depot.DownloadAsync);
    using var host = new FileSystemHost(new DepotVolume(manifest, reader));
    using var stop = new ManualResetEventSlim();
    Console.CancelKeyPress += (_, e) => { e.Cancel = true; stop.Set(); };
    int status = host.Mount(drive, null, true, 0);
    if (status < 0) throw new IOException($"WinFsp mount failed (0x{status:X8}).");
    try
    {
        Console.WriteLine($"Mounted read-only at {drive}");
        if (args[0] == "check")
            await CheckMountAsync(root, manifest, depot, reader);
        else
        {
            Console.WriteLine("Press Ctrl+C to unmount.");
            stop.Wait();
        }
    }
    finally
    {
        host.Unmount();
        Console.WriteLine($"Unmounted. WinFsp: {reader.Statistics}.");
        using var process = Process.GetCurrentProcess();
        Console.WriteLine($"Peak process working set: {process.PeakWorkingSet64:N0} bytes.");
    }
    return 0;
}
catch (Exception error)
{
    Console.Error.WriteLine($"{error.GetType().Name}: {error.Message}");
    return 1;
}

static async Task CheckMountAsync(string root, DepotManifest manifest, SteamDepot depot, ChunkReader reader)
{
    Console.WriteLine($"Root entries: {Directory.EnumerateFileSystemEntries(root).Count()}");
    Console.WriteLine(reader.Statistics);
    var files = manifest.Files!.Where(f => f.TotalSize > 0 && !f.Flags.HasFlag(EDepotFileFlag.Directory)).ToList();
    var big = files.MaxBy(f => f.TotalSize) ?? throw new IOException("No files to check.");
    string path = Path.Combine(root, big.FileName);
    var clock = Stopwatch.StartNew();
    using var stream = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.Read, 1, FileOptions.RandomAccess);
    Console.WriteLine($"Opened {big.FileName} in {clock.ElapsedMilliseconds} ms. {reader.Statistics}.");
    if ((ulong)stream.Length != big.TotalSize) throw new InvalidDataException("Size mismatch.");
    var chunk = big.Chunks[big.Chunks.Count / 2];
    int length = (int)Math.Min(4096, chunk.UncompressedLength);
    int start = ((int)chunk.UncompressedLength - length) / 2;
    long offset = (long)chunk.Offset + start;
    var sample = new byte[length];
    stream.Position = offset;
    clock.Restart();
    stream.ReadExactly(sample);
    Console.WriteLine($"{big.FileName} ({big.TotalSize:N0} bytes), {length} bytes at {offset} in {clock.ElapsedMilliseconds} ms.");
    Console.WriteLine(reader.Statistics);

    // Independent CDN read bypassing the filesystem's range selection and copy logic.
    var expected = new byte[chunk.UncompressedLength];
    try
    {
        await depot.DownloadAsync(chunk, expected);
        if (!sample.AsSpan().SequenceEqual(expected.AsSpan(start, length)))
            throw new InvalidDataException("Range mismatch.");
    }
    finally { CryptographicOperations.ZeroMemory(expected); }
    using var mapping = MemoryMappedFile.CreateFromFile(stream, null, 0, MemoryMappedFileAccess.Read,
        HandleInheritability.None, true);
    using var view = mapping.CreateViewStream(offset, length, MemoryMappedFileAccess.Read);
    var mapped = new byte[length];
    view.ReadExactly(mapped);
    if (!mapped.SequenceEqual(sample)) throw new InvalidDataException("Mapped range mismatch.");
    Console.WriteLine("Random and memory-mapped reads match the CDN.");
    Console.WriteLine(reader.Statistics);

    var small = files.Where(f => f.TotalSize <= 1024 * 1024 && f.FileHash.Length == 20).MinBy(f => f.TotalSize);
    if (small != null)
    {
        using var input = File.OpenRead(Path.Combine(root, small.FileName));
        if (!SHA1.HashData(input).SequenceEqual(small.FileHash))
            throw new InvalidDataException("File hash mismatch.");
        Console.WriteLine($"{small.FileName} matches manifest SHA-1.");
    }
}
