using System.Security.Cryptography;
using System.Text;
using SteamFS;
using SteamKit2.CDN;
using static SteamKit2.DepotManifest;

internal static class DecoderTests
{
    internal static void Run()
    {
        // Raw LZMA1 of 512 copies of "SteamFS." wrapped in a VZip frame.
        byte[] frame = Convert.FromHexString(
            "565a6110c86ff05d0000800000299d08a624bab74de878b4c963469cf5fad826" +
            "f9dca15e11f91ddb2bc238bec73d3cffffe72b800010c86ff0001000007a76");
        var expected = Encoding.ASCII.GetBytes(string.Concat(Enumerable.Repeat("SteamFS.", 512)));
        using var aes = Aes.Create();
        byte[] Encrypt(byte[] bytes) =>
            [.. aes.EncryptEcb(aes.IV, PaddingMode.None), .. aes.EncryptCbc(bytes, aes.IV, PaddingMode.PKCS7)];
        byte[] encrypted = Encrypt(frame);
        var hash = SHA1.HashData(expected);
        uint checksum = DepotChunk.AdlerHash(expected);
        ChunkData Chunk(uint adler) => new(hash, adler, 0, (uint)encrypted.Length, (uint)expected.Length);
        var chunk = Chunk(checksum);
        var result = new byte[expected.Length];
        long before = ChunkDecoder.Native;
        if (ChunkDecoder.Process(chunk, encrypted, result, aes.Key) != result.Length ||
            !expected.AsSpan().SequenceEqual(result) || ChunkDecoder.Native - before != (ChunkDecoder.Enabled ? 1 : 0))
            throw new Exception("Decoder failed byte comparison or used the wrong backend");

        void Reject(ChunkData data, byte[] input)
        {
            try { ChunkDecoder.Process(data, input, result, aes.Key); }
            catch (InvalidDataException) { return; }
            throw new Exception("Bad chunk accepted");
        }
        Reject(chunk, encrypted[..^1]);
        Reject(Chunk(checksum ^ 1), encrypted);
        frame[^1] ^= 1;
        Reject(chunk, Encrypt(frame));
        if (ChunkDecoder.Enabled)
        {
            hash[0] ^= 1;
            Reject(Chunk(checksum), encrypted);
        }
        Console.WriteLine($"PASS VZip decode, truncation, corrupt frame and checksum (native {ChunkDecoder.Enabled})");
    }
}
