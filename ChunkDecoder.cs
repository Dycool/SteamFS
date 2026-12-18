using System.Buffers;
using System.Buffers.Binary;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using SteamKit2;
using SteamKit2.CDN;

namespace SteamFS;

internal static class ChunkDecoder
{
    // Pass the property bytes and compressed stream together. The managed
    // caller validates the range against the decrypted frame before this call.
    [DllImport("SteamFS.Lzma.dll", ExactSpelling = true)]
    [DefaultDllImportSearchPaths(DllImportSearchPath.AssemblyDirectory | DllImportSearchPath.System32)]
    private static extern int SteamFS_Decode(ref byte input, int length, [Out] byte[] output, int capacity);

    internal static bool Enabled { get; } =
        RuntimeInformation.ProcessArchitecture == Architecture.X64 &&
        File.Exists(Path.Combine(AppContext.BaseDirectory, "SteamFS.Lzma.dll"));

    private static long native;
    internal static long Native => Interlocked.Read(ref native);

    internal static int Process(DepotManifest.ChunkData chunk, ReadOnlySpan<byte> raw, byte[] output, byte[] key)
    {
        if (raw.Length != chunk.CompressedLength || raw.Length < 32 || output.Length != chunk.UncompressedLength)
            throw new InvalidDataException("Invalid Steam chunk length.");
        if (!Enabled) return DepotChunk.Process(chunk, raw, output, key);
        using var aes = Aes.Create();
        aes.Key = key;
        Span<byte> iv = stackalloc byte[16];
        aes.DecryptEcb(raw[..16], iv, PaddingMode.None);
        byte[] scratch = ArrayPool<byte>.Shared.Rent(raw.Length);
        try
        {
            int length = aes.DecryptCbc(raw[16..], iv, scratch, PaddingMode.PKCS7);
            var frame = scratch.AsSpan(0, length);
            if (frame.StartsWith("VZa"u8))
            {
                if (length <= 22 || !frame.EndsWith("zv"u8) ||
                    BinaryPrimitives.ReadUInt32LittleEndian(frame[^6..]) != chunk.UncompressedLength)
                    throw new InvalidDataException("Invalid VZip frame.");
                // The native allocator caps probability tables at 64 KiB.
                // Let SteamKit handle unsupported streams and other codecs.
                if (SteamFS_Decode(ref frame[7], length - 17, output, output.Length) != 0)
                {
                    if (DepotChunk.AdlerHash(output) != chunk.Checksum ||
                        !SHA1.HashData(output).AsSpan().SequenceEqual(chunk.ChunkID))
                        throw new InvalidDataException("Invalid decoded Steam chunk.");
                    Interlocked.Increment(ref native);
                    return output.Length;
                }
            }
        }
        finally { ArrayPool<byte>.Shared.Return(scratch, clearArray: true); }
        return DepotChunk.Process(chunk, raw, output, key);
    }
}
