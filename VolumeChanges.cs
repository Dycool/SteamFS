using System.Runtime.InteropServices;

namespace SteamFS;

internal sealed partial class VolumeTree
{
    internal uint AppId;
    internal Overlay? Changes;
    internal bool Writable;
    private string Relative(string name) => name[(Root.Path.Length + 1)..];

    internal void Attach(Overlay changes)
    {
        Changes = changes;
        Writable = true;
        foreach (var e in entries.Values)
        {
            if (e.File != null)
            {
                e.Source = Relative(e.Path);
                e.Info.FileAttributes = (uint)FileAttributes.Archive;
            }
        }
        var rows = changes.Rows(AppId);
        // Resolve all sources before applying tombstones for renamed originals.
        var sources = new Dictionary<string, DepotFile>();
        foreach (var row in rows.Where(r => r.BaseLength > 0))
        {
            var file = entries.GetValueOrDefault(Path.Combine(Root.Path, row.Source))?.File;
            if (file == null || file.Hash != row.Hash || file.Size < (ulong)row.BaseLength)
                throw new IOException($"Base file changed for {row.Path}. Local changes preserved in {changes.Location}.");
            sources[row.Path] = file;
        }
        // Remove children before deleted parents. Restore new parents before children.
        foreach (var row in rows.Where(r => r.Kind < 0).Reverse().Concat(rows.Where(r => r.Kind >= 0)))
        {
            var path = Path.Combine(Root.Path, row.Path);
            if (entries.TryGetValue(path, out var old))
            {
                if (old.Children != null && row.Kind == 1) continue;
                if (old.Children?.Count > 0)
                    throw new IOException($"Directory conflict at {row.Path}. Local changes preserved in {changes.Location}.");
                Detach(old);
            }
            if (row.Kind < 0) continue;
            var parent = entries[Path.GetDirectoryName(path)!];
            var entry = Add(path, parent, DateTime.FromFileTimeUtc(row.Time), null);
            if (row.Kind == 0) entry.Children = null;
            entry.File = sources.GetValueOrDefault(row.Path);
            Apply(entry, row);
        }
        Sort();
    }

    private void Detach(Entry e)
    {
        entries.Remove(e.Path);
        entries[Path.GetDirectoryName(e.Path)!].Children!.Remove(e);
    }

    private static void Apply(Entry e, Overlay.Row row)
    {
        e.Source = row.Source;
        e.BaseLength = (ulong)row.BaseLength;
        e.Info.FileSize = (ulong)row.Size;
        e.Info.AllocationSize = ((ulong)row.Size + 4095) & ~4095UL;
        e.Info.LastWriteTime = e.Info.ChangeTime = (ulong)row.Time;
        e.Info.FileAttributes = (uint)(row.Kind == 1 ? FileAttributes.Directory : FileAttributes.Archive);
        e.Modified = true;
    }

    private Overlay.Row State(Entry e, long size, string? name = null) =>
        new(Relative(name ?? e.Path), e.Children == null ? 0 : 1, e.Source, e.File?.Hash ?? "",
            Math.Min((long)e.BaseLength, size), size, DateTime.UtcNow.ToFileTimeUtc());

    internal static bool ValidName(string name) =>
        name.Length is > 0 and <= 255 && !name.EndsWith('.') && !name.EndsWith(' ') &&
        name.IndexOfAny(Path.GetInvalidFileNameChars()) < 0;

    internal Entry Create(Entry parent, string leaf, bool directory)
    {
        lock (this)
        {
            string path = Path.Combine(parent.Path, leaf);
            if (!ValidName(leaf) || entries.ContainsKey(path) || parent.Children == null ||
                entries.GetValueOrDefault(parent.Path) != parent)
                throw new IOException("Invalid or occupied path.");
            var row = new Overlay.Row(Relative(path), directory ? 1 : 0, "", "", 0, 0, DateTime.UtcNow.ToFileTimeUtc());
            Changes!.Update(AppId, row, 0, null);
            var e = Add(path, parent, DateTime.UtcNow, null);
            if (!directory) e.Children = null;
            Apply(e, row);
            parent.Children.Sort(CompareNames);
            return e;
        }
    }

    private static int CompareNames(Entry a, Entry b) => StringComparer.OrdinalIgnoreCase.Compare(a.Name, b.Name);

    internal void Change(Entry e, long offset, byte[]? data)
    {
        lock (this)
        {
            if (entries.GetValueOrDefault(e.Path) != e || e.Children != null) throw new IOException("Stale handle.");
            long size = data == null ? offset : Math.Max((long)e.Info.FileSize, checked(offset + data.Length));
            var row = State(e, size);
            Changes!.Update(AppId, row, offset, data);
            Apply(e, row);
        }
    }

    internal void Remove(Entry e)
    {
        lock (this)
        {
            if (e == Root || e.Children?.Count > 0 || entries.GetValueOrDefault(e.Path) != e) return;
            Changes!.Remove(AppId, Relative(e.Path));
            Detach(e);
        }
    }

    internal bool Move(Entry e, Entry parent, string leaf, bool replace)
    {
        lock (this)
        {
            if (!ValidName(leaf) || e.Children != null || parent.Children == null ||
                entries.GetValueOrDefault(e.Path) != e || entries.GetValueOrDefault(parent.Path) != parent)
                return false;
            string dest = Path.Combine(parent.Path, leaf);
            if (e.Path == dest) return true;
            var old = entries.GetValueOrDefault(dest);
            if (old != null && old != e && (!replace || old.Children != null)) return false;
            var row = State(e, (long)e.Info.FileSize, dest);
            Changes!.Remove(AppId, Relative(e.Path), row);
            if (old != null && old != e) Detach(old);
            Detach(e);
            e.Path = dest;
            e.Name = leaf;
            entries.Add(dest, e);
            parent.Children.Add(e);
            parent.Children.Sort(CompareNames);
            Apply(e, row);
            return true;
        }
    }

    // Caller holds the tree lock. Compare local edits, untouched manifest
    // ranges and zero extensions separately. Unknown data must still be written.
    internal bool AlreadyStored(Entry e, ChunkReader reader, ulong offset, byte[] data)
    {
        if (e.File == null || entries.GetValueOrDefault(e.Path) != e) return false;
        long start = checked((long)offset), end = checked(start + data.Length);
        long cursor = start;
        bool GapMatches(long until)
        {
            int n = (int)(until - cursor);
            int original = (int)Math.Clamp((long)e.BaseLength - cursor, 0, n);
            var gap = data.AsSpan((int)(cursor - start), n);
            return !gap[original..].ContainsAnyExcept((byte)0) &&
                (original == 0 || reader.MatchesCached(e.File, (ulong)cursor, gap[..original]));
        }
        foreach (var (pos, stored) in Changes!.Ranges(AppId, Relative(e.Path), start, end))
        {
            if (pos > cursor && !GapMatches(pos)) return false;
            cursor = Math.Max(cursor, pos);
            int n = (int)(Math.Min(end, pos + stored.Length) - cursor);
            if (!data.AsSpan((int)(cursor - start), n).SequenceEqual(stored.AsSpan((int)(cursor - pos), n)))
                return false;
            cursor += n;
        }
        return GapMatches(end);
    }

    internal uint ReadChanged(Entry e, ChunkReader reader, IntPtr buffer, ulong offset, uint length)
    {
        long start = checked((long)offset);
        int count;
        long limit;
        List<(long Start, byte[] Data)> ranges;
        lock (this)
        {
            if (entries.GetValueOrDefault(e.Path) != e) throw new IOException("Stale handle.");
            if (offset >= e.Info.FileSize) return 0;
            count = checked((int)Math.Min(length, e.Info.FileSize - offset));
            limit = (long)e.BaseLength;
            ranges = Changes!.Ranges(AppId, Relative(e.Path), start, start + count);
        }
        long cursor = start;
        void Gap(long end)
        {
            if (cursor < limit && cursor < end)
            {
                int n = (int)(Math.Min(end, limit) - cursor);
                int dst = (int)(cursor - start);
                reader.ReadAsync(e.File!, (ulong)cursor, n,
                    (src, from, to, len) => Marshal.Copy(src, from, buffer + dst + to, len)).GetAwaiter().GetResult();
                cursor += n;
            }
            if (cursor < end)
            {
                int n = (int)(end - cursor);
                Marshal.Copy(new byte[n], 0, buffer + (int)(cursor - start), n);
                cursor = end;
            }
        }
        foreach (var (pos, data) in ranges)
        {
            Gap(pos);
            int n = (int)(Math.Min(start + count, pos + data.Length) - cursor);
            Marshal.Copy(data, (int)(cursor - pos), buffer + (int)(cursor - start), n);
            cursor += n;
        }
        Gap(start + count);
        return (uint)count;
    }
}
