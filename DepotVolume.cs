using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Principal;
using Fsp;
using SteamKit2;
using FileInfo = Fsp.Interop.FileInfo;
using VolumeInfo = Fsp.Interop.VolumeInfo;

namespace SteamFS;

internal sealed class DepotVolume : FileSystemBase
{
    private sealed class Entry(string path, FileInfo info, DepotFile? file)
    {
        public readonly string Path = path;
        public readonly string Name = System.IO.Path.GetFileName(path);
        public readonly FileInfo Info = info;
        public readonly DepotFile? File = file;
        public readonly List<Entry>? Children = file == null ? [] : null;
    }

    private readonly Dictionary<string, Entry> entries = new(StringComparer.OrdinalIgnoreCase);
    private readonly ChunkReader reader;
    private readonly byte[] security;
    private readonly ulong timestamp;
    private ulong total;

    public DepotVolume(DepotManifest manifest, ChunkReader reader)
    {
        this.reader = reader;
        timestamp = (ulong)manifest.CreationTime.ToFileTimeUtc();
        using var identity = WindowsIdentity.GetCurrent();
        var sid = identity.User!.Value;
        var descriptor = new RawSecurityDescriptor($"O:{sid}G:SYD:P(A;;FRFX;;;{sid})(A;;FRFX;;;SY)");
        security = new byte[descriptor.BinaryLength];
        descriptor.GetBinaryForm(security, 0);

        Add(@"\", null, null);
        foreach (var item in manifest.Files ?? throw new InvalidDataException("Missing manifest files."))
        {
            if (item.Flags.HasFlag(EDepotFileFlag.Symlink) || !string.IsNullOrEmpty(item.LinkTarget))
                throw new InvalidDataException("Symbolic links are unsupported.");
            var parts = item.FileName.Replace('/', '\\').Split('\\');
            var parent = entries[@"\"];
            for (int i = 0; i < parts.Length; i++)
            {
                string name = parts[i];
                if (name.Length is 0 or > 255 || name.EndsWith('.') || name.EndsWith(' ')
                    || name.IndexOfAny(Path.GetInvalidFileNameChars()) >= 0)
                    throw new InvalidDataException("Unsupported Windows path in manifest.");

                string path = Path.Combine(parent.Path, name);
                bool dir = i != parts.Length - 1 || item.Flags.HasFlag(EDepotFileFlag.Directory);
                if (entries.TryGetValue(path, out var existing))
                {
                    if (!dir || existing.File != null)
                        throw new InvalidDataException($"Conflicting manifest entries at {path}.");
                    parent = existing;
                }
                else
                    parent = Add(path, parent, dir ? null : new DepotFile(item));
            }
        }
        foreach (var entry in entries.Values)
            entry.Children?.Sort((a, b) => StringComparer.OrdinalIgnoreCase.Compare(a.Name, b.Name));
    }

    private Entry Add(string path, Entry? parent, DepotFile? file)
    {
        ulong size = file?.Size ?? 0;
        var info = new FileInfo
        {
            FileAttributes = (uint)(file == null ? FileAttributes.Directory : FileAttributes.ReadOnly),
            CreationTime = timestamp, LastAccessTime = timestamp, LastWriteTime = timestamp, ChangeTime = timestamp,
            FileSize = size, AllocationSize = (size + 4095) & ~4095UL,
            IndexNumber = (ulong)entries.Count + 1
        };
        total = checked(total + info.AllocationSize);
        var entry = new Entry(path, info, file);
        entries.Add(path, entry);
        parent?.Children!.Add(entry);
        return entry;
    }

    public override int Init(object host)
    {
        var fs = (FileSystemHost)host;
        fs.SectorSize = 4096;
        fs.SectorsPerAllocationUnit = 1;
        fs.MaxComponentLength = 255;
        fs.CasePreservedNames = true;
        fs.UnicodeOnDisk = true;
        fs.PersistentAcls = true;
        fs.FileInfoTimeout = 10000;
        fs.VolumeCreationTime = timestamp;
        fs.FileSystemName = "SteamFS";
        return STATUS_SUCCESS;
    }

    public override int GetVolumeInfo(out VolumeInfo info)
    {
        info = new VolumeInfo { TotalSize = Math.Max(total, 4096UL), FreeSize = 0 };
        info.SetVolumeLabel("SteamFS");
        return STATUS_SUCCESS;
    }

    public override int GetSecurityByName(string name, out uint attributes, ref byte[] descriptor)
    {
        entries.TryGetValue(name, out var entry);
        attributes = entry?.Info.FileAttributes ?? 0;
        if (entry == null) return STATUS_OBJECT_NAME_NOT_FOUND;
        if (descriptor != null) descriptor = security;
        return STATUS_SUCCESS;
    }

    public override int GetSecurity(object node, object desc, ref byte[] descriptor)
    {
        descriptor = security;
        return STATUS_SUCCESS;
    }

    public override int Open(string name, uint options, uint access, out object node, out object desc,
        out FileInfo info, out string normalized)
    {
        node = desc = null!;
        normalized = null!;
        info = default;
        if (!entries.TryGetValue(name, out var entry)) return STATUS_OBJECT_NAME_NOT_FOUND;
        const FileSystemRights writes = FileSystemRights.Write | FileSystemRights.Delete |
            FileSystemRights.DeleteSubdirectoriesAndFiles | FileSystemRights.ChangePermissions | FileSystemRights.TakeOwnership;
        if ((access & (uint)writes) != 0) return STATUS_MEDIA_WRITE_PROTECTED;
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
        var file = ((Entry)node).File;
        if (file == null) return STATUS_FILE_IS_A_DIRECTORY;
        if (length == 0) return STATUS_SUCCESS;
        if (offset >= file.Size) return STATUS_END_OF_FILE;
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
