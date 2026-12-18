using System.Runtime.InteropServices;
using Entry = SteamFS.VolumeTree.Entry;
using FileInfo = Fsp.Interop.FileInfo;

namespace SteamFS;

internal sealed partial class DepotVolume
{
    private static bool Writable(Entry entry) => entry.Owner.Changes != null ||
        (entry.Subtree != null && entry.Owner.Writable);

    private Entry? Parent(string path)
    {
        var parent = tree.Find(Path.GetDirectoryName(path)!);
        return parent?.Subtree?.Value.GetAwaiter().GetResult().Root ?? parent;
    }

    public override int Create(string name, uint options, uint access, uint attributes, byte[] descriptor,
        ulong allocation, out object node, out object desc, out FileInfo info, out string normalized)
    {
        node = desc = null!;
        normalized = null!;
        info = default;
        var parent = Parent(name);
        if (parent == null) return STATUS_OBJECT_PATH_NOT_FOUND;
        if (parent.Owner.Changes == null) return STATUS_MEDIA_WRITE_PROTECTED;
        if (cachedReads) HandleCache.Disable();
        var entry = parent.Owner.Create(parent, Path.GetFileName(name), (options & 1) != 0);
        info = entry.Info;
        normalized = entry.Path;
        node = entry;
        return STATUS_SUCCESS;
    }

    public override int Write(object node, object desc, IntPtr buffer, ulong offset, uint length,
        bool append, bool constrained, out uint bytes, out FileInfo info)
    {
        var e = (Entry)node;
        bytes = 0;
        info = e.Info;
        if (e.Owner.Changes == null) return STATUS_MEDIA_WRITE_PROTECTED;
        lock (e.Owner)
        {
            if (append) offset = e.Info.FileSize;
            if (constrained)
            {
                if (offset >= e.Info.FileSize) return STATUS_SUCCESS;
                length = (uint)Math.Min(length, e.Info.FileSize - offset);
            }
            if (length == 0) return STATUS_SUCCESS;
            var data = new byte[length];
            Marshal.Copy(buffer, data, 0, data.Length);
            // A cached read handle can trigger a full-page writeback on
            // truncate. Elide it only if the entire range is already durable.
            if (!constrained || !e.Owner.AlreadyStored(e, reader, offset, data))
                e.Owner.Change(e, checked((long)offset), data);
            bytes = length;
            info = e.Info;
            return STATUS_SUCCESS;
        }
    }

    public override int Overwrite(object node, object desc, uint attrs, bool replace, ulong allocation,
        out FileInfo info) => SetFileSize(node, desc, 0, false, out info);

    public override int SetFileSize(object node, object desc, ulong size, bool allocation, out FileInfo info)
    {
        var e = (Entry)node;
        info = e.Info;
        if (e.Owner.Changes == null) return STATUS_MEDIA_WRITE_PROTECTED;
        lock (e.Owner)
        {
            if (!allocation || size < e.Info.FileSize) e.Owner.Change(e, checked((long)size), null);
            info = e.Info;
        }
        return STATUS_SUCCESS;
    }

    public override int Flush(object node, object desc, out FileInfo info)
    {
        // Each write already committed with synchronous=FULL.
        info = (node as Entry)?.Info ?? default;
        return STATUS_SUCCESS;
    }

    public override int CanDelete(object node, object desc, string name)
    {
        var e = (Entry)node;
        if (e.Owner.Changes == null || e == e.Owner.Root) return STATUS_ACCESS_DENIED;
        return e.Children?.Count > 0 ? STATUS_DIRECTORY_NOT_EMPTY : STATUS_SUCCESS;
    }

    public override void Cleanup(object node, object desc, string name, uint flags)
    {
        var e = (Entry)node;
        if ((flags & CleanupDelete) != 0 && e.Owner.Changes != null) e.Owner.Remove(e);
    }

    public override int Rename(object node, object desc, string name, string dest, bool replace)
    {
        var e = (Entry)node;
        var parent = Parent(dest);
        if (parent == null || e.Owner != parent.Owner || e.Owner.Changes == null) return STATUS_ACCESS_DENIED;
        return e.Owner.Move(e, parent, Path.GetFileName(dest), replace) ? STATUS_SUCCESS : STATUS_ACCESS_DENIED;
    }
}
