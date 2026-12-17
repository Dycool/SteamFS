using System.Reflection.PortableExecutable;
using System.Text;
using Entry = SteamFS.VolumeTree.Entry;

namespace SteamFS;

// Look up imports in the same manifest directory. Never load a remote module
// into the filesystem process or resolve a DLL name against a physical path.
internal static class StartupReads
{
    internal static async Task WarmAsync(Entry exe, ChunkReader reader)
    {
        var tree = exe.Owner;
        string folder = Path.GetDirectoryName(exe.Path)!;
        var seen = new HashSet<DepotFile>();
        var candidates = new List<DepotFile> { exe.File! };
        for (int level = 0; level < 2; level++)
        {
            var next = new List<DepotFile>();
            await Parallel.ForEachAsync(candidates, new ParallelOptions { MaxDegreeOfParallelism = 4 },
                async (file, _) =>
                {
                    try
                    {
                        foreach (var name in await Imports(file, reader))
                        {
                            if (!name.EndsWith(".dll", StringComparison.OrdinalIgnoreCase) ||
                                !VolumeTree.ValidName(name) || Path.GetFileName(name) != name) continue;
                            var sibling = tree.Find(Path.Combine(folder, name));
                            if (sibling?.File == null || sibling.Modified || sibling.File.Chunks.Count == 0) continue;
                            lock (seen)
                            {
                                if (seen.Count == 32 || !seen.Add(sibling.File)) continue;
                                next.Add(sibling.File);
                            }
                        }
                    }
                    catch (Exception) { /* Missing or unfamiliar headers can use ordinary reads. */ }
                });
            candidates = next;
        }
        await Parallel.ForEachAsync(candidates, new ParallelOptions { MaxDegreeOfParallelism = 4 },
            async (file, _) => await reader.WarmAsync(file, 0));
    }

    internal static async Task<List<string>> Imports(DepotFile file, ChunkReader reader)
    {
        async Task<byte[]> Region(int offset, int length)
        {
            byte[] data = new byte[length];
            int n = await reader.ReadAsync(file, checked((ulong)offset), length,
                (a, s, t, count) => Array.Copy(a, s, data, t, count));
            if (n != length) throw new InvalidDataException();
            return data;
        }

        using var stream = new MemoryStream(await Region(0, (int)Math.Min(file.Size, 4096UL)));
        var headers = new PEHeaders(stream);
        if (headers.PEHeader == null) return [];
        var imports = headers.PEHeader.ImportTableDirectory;
        if (imports.Size < 20 || !headers.TryGetDirectoryOffset(imports, out int offset)) return [];
        byte[] table = await Region(offset, Math.Min(imports.Size, 20 * 128));
        var names = new List<string>();
        for (int i = 0; i + 20 <= table.Length; i += 20)
        {
            int rva = BitConverter.ToInt32(table, i + 12);
            if (rva == 0) break;
            if (!headers.TryGetDirectoryOffset(new DirectoryEntry(rva, 1), out int pos)) continue;
            var bytes = await Region(pos, 128);
            int end = Array.IndexOf(bytes, (byte)0);
            if (end > 0) names.Add(Encoding.ASCII.GetString(bytes, 0, end));
        }
        return names;
    }
}
