using System.Diagnostics;
using System.IO.MemoryMappedFiles;
using System.Security.Cryptography;
using Fsp;
using SteamFS;
using SteamKit2;

Console.WriteLine("WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos");
Console.WriteLine("https://github.com/winfsp/winfsp");

static string StopEvent(char drive) => $@"Local\SteamFS-Stop-{char.ToUpperInvariant(drive)}";
if (args is ["unmount", { Length: 2 } letter] && char.IsAsciiLetter(letter[0]) && letter[1] == ':')
{
    if (!EventWaitHandle.TryOpenExisting(StopEvent(letter[0]), out var signal))
    {
        Console.Error.WriteLine("No SteamFS mount found for that letter.");
        return 1;
    }
    using (signal) signal.Set();
    return 0;
}

if (args is ["login"] or ["logout"])
{
    try
    {
        if (args[0] == "logout")
        {
            SessionStore.Current.Forget();
            Console.WriteLine("Local session removed. Unmount existing drives to end their connections.");
        }
        else
        {
            using var login = new SteamSession();
            await login.ConnectAsync(qr: true, remember: true);
            Console.WriteLine("Session saved for this Windows user. Remount to use it.");
        }
        return 0;
    }
    catch (Exception ex)
    {
        Console.Error.WriteLine($"SteamFS {args[0]} failed ({ex.GetType().Name}).");
        return 1;
    }
}

uint prepare = 0;
bool preloading = args.LastOrDefault()?.StartsWith("--prepare=", StringComparison.Ordinal) == true &&
    args[0] == "library" && uint.TryParse(args[^1]["--prepare=".Length..], out prepare) && prepare > 0;
bool learn = preloading || (args.LastOrDefault() == "--profiles" && args[0] is "library" or "game");
if (learn) args = args[..^1];
bool qr = args.LastOrDefault() == "--qr";
if (qr) args = args[..^1];
bool library = args is ["library", _];
bool gameMode = args is ["game" or "check-game", _, _];
uint appId = 0, depotId = 0;
if (!(library || (gameMode && uint.TryParse(args[1], out appId))
    || (args is ["mount" or "check", _, _, _] && uint.TryParse(args[1], out appId)
        && uint.TryParse(args[2], out depotId)))
    || args[^1].Length != 2 || !char.IsAsciiLetter(args[^1][0]) || args[^1][1] != ':')
{
    Console.Error.WriteLine("Usage: SteamFS login | logout");
    Console.Error.WriteLine("       SteamFS library <drive:> [--qr] [--profiles|--prepare=<app-id>]");
    Console.Error.WriteLine("       SteamFS <mount|check> <app-id> <depot-id> <drive:> [--qr]");
    Console.Error.WriteLine("       SteamFS game <app-id> <drive:> [--qr] [--profiles]");
    Console.Error.WriteLine("       SteamFS check-game <app-id> <drive:> [--qr]");
    return 2;
}

var drive = args[^1].ToUpperInvariant();
var root = drive + @"\";
if (Directory.GetLogicalDrives().Contains(root, StringComparer.OrdinalIgnoreCase))
{
    Console.Error.WriteLine($"{drive} is already in use.");
    return 2;
}

try
{
    var policy = ReadPolicy.EnvironmentSettings();
    if (learn && policy.Mode == ReadMode.Demand)
        throw new ArgumentException("Demand mode excludes --profiles and --prepare.");
    using var session = new SteamSession();
    var saved = library && !qr ? SessionStore.Current.Load() : null;
    await session.ConnectAsync(qr, saved);
    using var reader = ChunkReader.Streaming(settings: policy);
    Console.WriteLine($"Read policy: {policy.Mode}, up to {policy.RamMiB} MiB, transfers {policy.Transfers?.ToString() ?? "auto"}.");
    var profiles = learn ? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
        "SteamFS", "profiles", session.Profile) : null;
    using var changes = library || args[0] == "game" ? new Overlay(Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
        "SteamFS", "overlays", session.Profile)) : null;
    VolumeTree tree;
    string? prepareFolder = null;
    List<MountedDepot> depots = [];
    string checkRoot = root;
    if (library)
    {
        bool authenticated = qr || saved != null;
        var games = authenticated ? await session.GamesAsync() : await session.LocalGamesAsync();
        Console.WriteLine($"{games.Length} games in the {(authenticated ? "account" : "local")} catalog.");
        tree = VolumeTree.Library(games, session.OpenGameAsync, changes, drive, profiles);
        if (preloading)
        {
            var title = games.FirstOrDefault(g => g.Id == prepare)
                ?? throw new IOException("Requested app is absent from the catalog.");
            prepareFolder = Path.Combine(@"\", title.Folder, "Files");
        }
    }
    else if (gameMode)
    {
        var game = new Game(appId, "App");
        tree = VolumeTree.Library([game], async id => depots = await session.OpenGameAsync(id), changes, drive, profiles);
        checkRoot = Path.Combine(root, game.Folder, "Files");
    }
    else
    {
        depots.Add(await session.OpenAsync(appId, depotId));
        tree = VolumeTree.FromDepots(@"\", depots);
    }
    using var host = new FileSystemHost(new DepotVolume(tree, reader));
    using var stop = new EventWaitHandle(false, EventResetMode.ManualReset, StopEvent(drive[0]));
    Console.CancelKeyPress += (_, e) => { e.Cancel = true; stop.Set(); };
    int status = host.Mount(drive, null, false, 0);
    if (status < 0) throw new IOException($"WinFsp mount failed (0x{status:X8}).");
    try
    {
        Console.WriteLine(changes == null ? $"Mounted read-only at {drive}" : $"Mounted at {drive} with local writes.");
        if (args[0] is "check" or "check-game")
        {
            Console.WriteLine($"Root entries: {Directory.EnumerateFileSystemEntries(checkRoot).Count()}");
            Console.WriteLine(reader.Statistics);
            await CheckMountAsync(checkRoot, depots, reader);
        }
        else
        {
            Console.WriteLine("Press Ctrl+C to unmount.");
            using var report = new Timer(_ => Console.WriteLine($"{DateTime.Now:HH:mm:ss} {reader.Statistics}"),
                null, TimeSpan.FromSeconds(5), TimeSpan.FromSeconds(5));
            if (prepareFolder != null)
            {
                try
                {
                    var gameTree = await tree.Find(prepareFolder)!.Subtree!.Value;
                    if (gameTree.Profile is { Count: > 0 } plan) plan.Prepare(reader);
                    else Console.WriteLine("No matching launch profile. Launch once to learn it.");
                }
                catch (Exception ex) { Console.Error.WriteLine($"Preparation unavailable ({ex.GetType().Name})."); }
            }
            stop.WaitOne();
        }
    }
    finally
    {
        host.Unmount();
        tree.SaveProfiles();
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

static async Task CheckMountAsync(string root, List<MountedDepot> depots, ChunkReader reader)
{
    var merged = depots.SelectMany(d => d.Manifest.Files!.Select(f => (File: f, Depot: d)))
        .GroupBy(pair => pair.File.FileName, StringComparer.OrdinalIgnoreCase).Select(group => group.Last())
        .Where(pair => pair.File.TotalSize > 0 && !pair.File.Flags.HasFlag(EDepotFileFlag.Directory)).ToList();
    if (merged.Count == 0) throw new IOException("No files to check.");
    var (big, depot) = merged.MaxBy(pair => pair.File.TotalSize);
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
        await depot.Download(chunk, expected);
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

    var small = merged.Select(p => p.File).Where(f => f.TotalSize <= 1024 * 1024 && f.FileHash.Length == 20).MinBy(f => f.TotalSize);
    if (small != null)
    {
        using var input = File.OpenRead(Path.Combine(root, small.FileName));
        if (!SHA1.HashData(input).SequenceEqual(small.FileHash))
            throw new InvalidDataException("File hash mismatch.");
        Console.WriteLine($"{small.FileName} matches manifest SHA-1.");
    }
}
