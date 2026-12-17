using System.Buffers.Binary;

namespace SteamFS;

// Parse only the directory of a Valve VPK v2. Each returned range belongs to a
// numbered archive. Embedded/preloaded data is already part of the index.
internal static class Cs2Assets
{
    internal record struct Icon(string Path, uint Offset, uint Length);

    internal static List<Icon> Icons(byte[] data)
    {
        if (data.Length < 28 || BitConverter.ToUInt32(data) != 0x55AA1234 || BitConverter.ToUInt32(data, 4) != 2)
            throw new InvalidDataException("Unknown VPK format.");
        int end = checked(28 + (int)BitConverter.ToUInt32(data, 8));
        if (end > data.Length) throw new InvalidDataException("Truncated VPK.");
        int pos = 28;
        int Field()
        {
            int zero = Array.IndexOf(data, (byte)0, pos, end - pos);
            if (zero < 0) throw new InvalidDataException("Invalid VPK directory.");
            int start = pos;
            pos = zero + 1;
            return zero - start;
        }
        List<Icon> results = [];
        while (Field() != 0)
        {
            int n;
            while ((n = Field()) != 0)
            {
                bool icon = data.AsSpan(pos - n - 1, n).StartsWith("panorama/images/icons/"u8);
                while (Field() != 0)
                {
                    var item = data.AsSpan(pos, 18);
                    int preload = BinaryPrimitives.ReadUInt16LittleEndian(item[4..]);
                    int id = BinaryPrimitives.ReadUInt16LittleEndian(item[6..]);
                    uint offset = BinaryPrimitives.ReadUInt32LittleEndian(item[8..]);
                    uint length = BinaryPrimitives.ReadUInt32LittleEndian(item[12..]);
                    if (icon && id != 0x7fff && length > 0)
                        results.Add(new Icon($@"game\csgo\pak01_{id:000}.vpk", offset, length));
                    pos += 18 + preload;
                }
            }
        }
        return results;
    }

    internal static async Task WarmAsync(VolumeTree tree, ChunkReader reader)
    {
        DepotFile? Lookup(string name) => tree.Find(Path.Combine(tree.Root.Path, name))?.File;
        var index = Lookup(@"game\csgo\pak01_dir.vpk");
        if (index == null || index.Size > 32 * 1024 * 1024) return;
        var data = new byte[index.Size];
        await reader.ReadAsync(index, 0, data.Length, (a, s, t, n) => Array.Copy(a, s, data, t, n));
        var icons = Icons(data);
        Array.Clear(data);
        HashSet<(DepotFile File, int Index)> chunks = [];
        foreach (var icon in icons)
        {
            var file = Lookup(icon.Path);
            ulong end = (ulong)icon.Offset + icon.Length;
            if (file == null || end > file.Size) continue;
            for (int i = file.FindChunk(icon.Offset); i < file.Chunks.Count && file.Chunks[i].Offset < end; i++)
                chunks.Add((file, i));
        }
        await Parallel.ForEachAsync(chunks.Take(128), new ParallelOptions { MaxDegreeOfParallelism = 4 },
            async (item, _) => await reader.WarmAsync(item.File, item.Index));
        Console.WriteLine($"CS2: indexed {icons.Count} HUD/UI assets across {chunks.Count} chunks.");
    }
}
