using SteamKit2;
using FileInfo = Fsp.Interop.FileInfo;

namespace SteamFS;

// A tree is built privately, then published as an immutable directory snapshot.
internal sealed class VolumeTree
{
    internal sealed class Entry(string path, FileInfo info, DepotFile? file, byte[]? shortcut)
    {
        public readonly string Path = path;
        public readonly string Name = System.IO.Path.GetFileName(path);
        public readonly FileInfo Info = info;
        public readonly DepotFile? File = file;
        public readonly byte[]? Shortcut = shortcut;
        public readonly List<Entry>? Children = file == null && shortcut == null ? [] : null;
        public Lazy<Task<VolumeTree>>? Subtree;
    }

    private static long nextIndex;
    private readonly Dictionary<string, Entry> entries = new(StringComparer.OrdinalIgnoreCase);
    public Entry Root { get; }
    private long size;
    public ulong Size => (ulong)Interlocked.Read(ref size);

    private VolumeTree(string path, DateTime time) => Root = Add(path, null, time);

    public static VolumeTree Library(IEnumerable<Game> games, Func<uint, Task<List<MountedDepot>>> open)
    {
        var time = DateTime.UtcNow;
        var tree = new VolumeTree(@"\", time);
        var gate = new SemaphoreSlim(1);
        foreach (var game in games)
        {
            var parent = tree.Add(Path.Combine(@"\", game.Folder), tree.Root, time);
            var files = tree.Add(Path.Combine(parent.Path, "Files"), parent, time);
            tree.Add(Path.Combine(parent.Path, "Play via Steam.url"), parent, time, shortcut: game.Shortcut);
            files.Subtree = new Lazy<Task<VolumeTree>>(async () =>
            {
                await gate.WaitAsync().ConfigureAwait(false);
                try
                {
                    var subtree = FromDepots(files.Path, await open(game.Id).ConfigureAwait(false));
                    Interlocked.Add(ref tree.size, subtree.size);
                    return subtree;
                }
                catch (Exception ex)
                {
                    Console.Error.WriteLine($"Cannot open app {game.Id}: {ex.Message} Remount to retry.");
                    throw;
                }
                finally { gate.Release(); }
            });
        }
        tree.Sort();
        return tree;
    }

    public Entry? Find(string name)
    {
        if (entries.TryGetValue(name, out var entry)) return entry;
        // Only descend for requests below \Game [id]\Files. Probing a game's
        // directory or reading its launch shortcut must not resolve depots.
        if (name.Length < 2) return null;
        int gameEnd = name.IndexOf('\\', 1);
        if (gameEnd < 0) return null;
        int folderEnd = name.IndexOf('\\', gameEnd + 1);
        if (folderEnd < 0 || !entries.TryGetValue(name[..folderEnd], out var folder)
            || folder.Subtree == null) return null;
        var subtree = folder.Subtree.Value.GetAwaiter().GetResult();
        return subtree.entries.GetValueOrDefault(name);
    }

    public static VolumeTree FromDepots(string path, IReadOnlyList<MountedDepot> depots)
    {
        var tree = new VolumeTree(path, depots[0].Manifest.CreationTime);
        // Valve's mount order gives later depots precedence at the same path.
        var merged = new Dictionary<string, (DepotManifest.FileData File, MountedDepot Depot)>(StringComparer.OrdinalIgnoreCase);
        foreach (var depot in depots)
        {
            foreach (var file in depot.Manifest.Files ?? throw new InvalidDataException("Missing manifest files."))
            {
                string key = file.FileName.Replace('/', '\\');
                if (merged.TryGetValue(key, out var previous) && ReferenceEquals(previous.Depot, depot))
                    throw new InvalidDataException($"Ambiguous path in depot: {key}");
                merged[key] = (file, depot);
            }
        }
        foreach (var (key, source) in merged)
        {
            var item = source.File;
            if (item.Flags.HasFlag(EDepotFileFlag.Symlink) || !string.IsNullOrEmpty(item.LinkTarget))
                throw new InvalidDataException("Symbolic links are unsupported.");
            var parts = key.Split('\\');
            var parent = tree.Root;
            for (int i = 0; i < parts.Length; i++)
            {
                string name = parts[i];
                if (name.Length is 0 or > 255 || name.EndsWith('.') || name.EndsWith(' ')
                    || name.IndexOfAny(Path.GetInvalidFileNameChars()) >= 0)
                    throw new InvalidDataException("Unsupported Windows path in manifest.");

                string full = Path.Combine(parent.Path, name);
                bool dir = i != parts.Length - 1 || item.Flags.HasFlag(EDepotFileFlag.Directory);
                if (tree.entries.TryGetValue(full, out var existing))
                {
                    if (!dir || existing.File != null)
                        throw new InvalidDataException($"Conflicting manifest entries at {full}.");
                    parent = existing;
                }
                else
                    parent = tree.Add(full, parent, source.Depot.Manifest.CreationTime,
                        dir ? null : new DepotFile(item, source.Depot.Download));
            }
        }
        tree.Sort();
        return tree;
    }

    private void Sort()
    {
        foreach (var entry in entries.Values)
            entry.Children?.Sort((a, b) => StringComparer.OrdinalIgnoreCase.Compare(a.Name, b.Name));
    }

    private Entry Add(string path, Entry? parent, DateTime time, DepotFile? file = null, byte[]? shortcut = null)
    {
        ulong timestamp = (ulong)time.ToFileTimeUtc();
        ulong size = file?.Size ?? (ulong)(shortcut?.Length ?? 0);
        var info = new FileInfo
        {
            FileAttributes = (uint)(file == null && shortcut == null ? FileAttributes.Directory | FileAttributes.NotContentIndexed : FileAttributes.ReadOnly),
            CreationTime = timestamp, LastAccessTime = timestamp, LastWriteTime = timestamp, ChangeTime = timestamp,
            FileSize = size, AllocationSize = (size + 4095) & ~4095UL,
            IndexNumber = (ulong)Interlocked.Increment(ref nextIndex)
        };
        this.size = checked(this.size + (long)info.AllocationSize);
        var entry = new Entry(path, info, file, shortcut);
        entries.Add(path, entry);
        parent?.Children!.Add(entry);
        return entry;
    }
}
