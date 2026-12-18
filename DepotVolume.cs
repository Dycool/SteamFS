using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Principal;
using Fsp;
using Entry = SteamFS.VolumeTree.Entry;
using FileInfo = Fsp.Interop.FileInfo;
using VolumeInfo = Fsp.Interop.VolumeInfo;

namespace SteamFS;

internal sealed partial class DepotVolume : FileSystemBase
{
    private readonly VolumeTree tree;
    private readonly ChunkReader reader;
    private readonly byte[] security;
    private readonly byte[] writableSecurity;
    private bool cachedReads;

    public DepotVolume(VolumeTree tree, ChunkReader reader)
    {
        this.tree = tree;
        this.reader = reader;
        using var identity = WindowsIdentity.GetCurrent();
        var sid = identity.User!.Value;
        var descriptor = new RawSecurityDescriptor($"O:{sid}G:SYD:P(A;;FRFX;;;{sid})(A;;FRFX;;;SY)");
        security = new byte[descriptor.BinaryLength];
        descriptor.GetBinaryForm(security, 0);
        descriptor = new RawSecurityDescriptor($"O:{sid}G:SYD:P(A;;0x1301bf;;;{sid})(A;;FRFX;;;SY)");
        writableSecurity = new byte[descriptor.BinaryLength];
        descriptor.GetBinaryForm(writableSecurity, 0);
    }

    public override int ExceptionHandler(Exception error) =>
        error is UnauthorizedAccessException ? STATUS_ACCESS_DENIED : STATUS_IO_DEVICE_ERROR;

    public override int Init(object host)
    {
        var fs = (FileSystemHost)host;
        fs.SectorSize = 4096;
        fs.SectorsPerAllocationUnit = 1;
        fs.MaxComponentLength = 255;
        fs.CasePreservedNames = true;
        fs.UnicodeOnDisk = true;
        fs.PersistentAcls = true;
        cachedReads = (!tree.Writable || HandleCache.Supported) &&
            Environment.GetEnvironmentVariable("STEAMFS_WINDOWS_CACHE") != "0";
        // WinFsp allows the Cache Manager to overlap reads to one file when
        // FileInfoTimeout is infinite. Bypass it for writes and overlay files.
        fs.FileInfoTimeout = cachedReads ? uint.MaxValue : tree.Writable ? 1000u : 10000u;
        fs.DirInfoTimeout = 1000;
        fs.VolumeInfoTimeout = 1000;
        fs.FlushAndPurgeOnCleanup = cachedReads;
        Console.WriteLine($"Windows read caching: {(cachedReads ? "enabled" : "disabled")}.");
        fs.VolumeCreationTime = tree.Root.Info.CreationTime;
        fs.FileSystemName = "SteamFS";
        return STATUS_SUCCESS;
    }

    public override int GetVolumeInfo(out VolumeInfo info)
    {
        info = new VolumeInfo { TotalSize = Math.Max(tree.Size, 4096UL), FreeSize = 0 };
        if (tree.Writable)
        {
            info.FreeSize = (ulong)new DriveInfo(Path.GetPathRoot(Environment.GetFolderPath(
                Environment.SpecialFolder.LocalApplicationData))!).AvailableFreeSpace;
            info.TotalSize += info.FreeSize;
        }
        info.SetVolumeLabel("SteamFS");
        return STATUS_SUCCESS;
    }

    public override int GetSecurityByName(string name, out uint attributes, ref byte[] descriptor)
    {
        var entry = tree.Find(name);
        attributes = entry?.Info.FileAttributes ?? 0;
        if (entry == null) return STATUS_OBJECT_NAME_NOT_FOUND;
        if (descriptor != null) descriptor = Writable(entry) ? writableSecurity : security;
        return STATUS_SUCCESS;
    }

    public override int GetSecurity(object node, object desc, ref byte[] descriptor)
    {
        descriptor = Writable((Entry)node) ? writableSecurity : security;
        return STATUS_SUCCESS;
    }

    public override int Open(string name, uint options, uint access, out object node, out object desc,
        out FileInfo info, out string normalized)
    {
        node = desc = null!;
        normalized = null!;
        info = default;
        var entry = tree.Find(name);
        if (entry == null) return STATUS_OBJECT_NAME_NOT_FOUND;
        const FileSystemRights writes = FileSystemRights.Write | FileSystemRights.Delete |
            FileSystemRights.DeleteSubdirectoriesAndFiles | FileSystemRights.ChangePermissions | FileSystemRights.TakeOwnership;
        if ((access & (uint)writes) != 0 && !Writable(entry)) return STATUS_MEDIA_WRITE_PROTECTED;
        if (cachedReads && tree.Writable && (entry.Modified || (access & (uint)writes) != 0))
            HandleCache.Disable();
        node = entry;
        normalized = entry.Path;
        info = entry.Info;
        return STATUS_SUCCESS;
    }

    public override int GetFileInfo(object node, object desc, out FileInfo info)
    {
        info = ((Entry)node).Info;
        return STATUS_SUCCESS;
    }

    public override int Read(object node, object desc, IntPtr buffer, ulong offset, uint length, out uint bytes)
    {
        bytes = 0;
        var entry = (Entry)node;
        if (entry.Shortcut is { } link)
        {
            if (offset >= (ulong)link.Length) return STATUS_END_OF_FILE;
            bytes = Math.Min(length, (uint)link.Length - (uint)offset);
            Marshal.Copy(link, (int)offset, buffer, (int)bytes);
            return STATUS_SUCCESS;
        }
        if (entry.Modified && entry.Children == null)
        {
            bytes = entry.Owner.ReadChanged(entry, reader, buffer, offset, length);
            return bytes == 0 && length != 0 ? STATUS_END_OF_FILE : STATUS_SUCCESS;
        }
        var file = entry.File;
        if (file == null) return STATUS_FILE_IS_A_DIRECTORY;
        if (length == 0) return STATUS_SUCCESS;
        if (offset >= file.Size) return STATUS_END_OF_FILE;
        entry.Owner.Profile?.Record(file, offset, length, reader);
        if (entry.Name.EndsWith(".exe", StringComparison.OrdinalIgnoreCase)
            && Interlocked.Exchange(ref entry.WarmStarted, 1) == 0)
            reader.StartWarmup(entry);
        try
        {
            bytes = (uint)reader.ReadAsync(file, offset, checked((int)length),
                (source, start, target, count) => Marshal.Copy(source, start, buffer + target, count))
                .GetAwaiter().GetResult();
            return STATUS_SUCCESS;
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"Read failed at {offset} ({ex.GetType().Name}).");
            return STATUS_IO_DEVICE_ERROR;
        }
    }

    public override int ReadDirectory(object node, object desc, string pattern, string marker,
        IntPtr buffer, uint length, out uint bytes)
    {
        if (((Entry)node).Subtree is { } subtree)
            node = subtree.Value.GetAwaiter().GetResult().Root;
        lock (((Entry)node).Owner)
            return base.ReadDirectory(node, desc, pattern, marker, buffer, length, out bytes);
    }

    public override bool ReadDirectoryEntry(object node, object desc, string pattern, string marker,
        ref object context, out string name, out FileInfo info)
    {
        var children = ((Entry)node).Children!;
        int index = context as int? ?? 0;
        if (context == null && marker != null)
        {
            int high = children.Count;
            while (index < high)
            {
                int mid = index + (high - index) / 2;
                if (StringComparer.OrdinalIgnoreCase.Compare(children[mid].Name, marker) <= 0)
                    index = mid + 1;
                else high = mid;
            }
        }
        if (index >= children.Count)
        {
            name = null!;
            info = default;
            return false;
        }
        context = index + 1;
        name = children[index].Name;
        info = children[index].Info;
        return true;
    }
}
