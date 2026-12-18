using System.Buffers;
using System.Diagnostics;
using System.Net;
using System.Security.Cryptography;
using SteamKit2;
using SteamKit2.CDN;

namespace SteamFS;

internal sealed class SteamDepot(SteamClient steam, Client cdn, uint appId, uint depotId) : IDisposable
{
    private Server[] servers = [];
    private byte[] key = [];
    private int preferred;
    private CdnRoutes routes = null!;
    private readonly Latency network = new(), decode = new();
    private long downloads, compressedBytes;

    public async Task<DepotManifest> LoadAsync(ulong gid)
    {
        if (gid == 0) throw new IOException("No public manifest for this app/depot pair.");
        var apps = steam.GetHandler<SteamApps>()!;
        var access = await apps.GetDepotDecryptionKey(depotId, appId);
        if (access.Result != EResult.OK)
            throw new UnauthorizedAccessException($"Steam denied the depot key ({access.Result}).");
        key = access.DepotKey;
        var content = steam.GetHandler<SteamContent>()!;
        var code = await content.GetManifestRequestCode(depotId, appId, gid);
        if (code == 0)
            throw new UnauthorizedAccessException("Steam did not authorize the manifest.");

        servers = (await content.GetServersForSteamPipe())
            .Where(s => s.Type is "CDN" or "SteamCache" && s.Protocol == Server.ConnectionProtocol.HTTPS
                && s.Host != null && s.VHost != null
                && (s.AllowedAppIds.Length == 0 || s.AllowedAppIds.Contains(appId)))
            .OrderBy(s => s.WeightedLoad).DistinctBy(s => s.Host).ToArray();
        if (servers.Length == 0)
            throw new IOException("Steam returned no eligible HTTPS content servers.");

        var manifest = await RequestAsync((s, auth) =>
            cdn.DownloadManifestAsync(depotId, gid, code, s, key, cdnAuthToken: auth));
        if (manifest.DepotID != depotId || manifest.ManifestGID != gid || manifest.FilenamesEncrypted)
            throw new InvalidDataException("Unexpected or encrypted manifest.");
        Console.WriteLine($"Manifest {gid}, {manifest.Files?.Count} entries, {manifest.TotalUncompressedSize:N0} logical bytes.");
        routes = new CdnRoutes(Math.Min(4, servers.Length));
        return manifest;
    }

    public async Task<int> DownloadAsync(DepotManifest.ChunkData chunk, byte[] destination)
    {
        int lane = routes.Acquire();
        long started = Stopwatch.GetTimestamp();
        bool success = false;
        try
        {
            var count = await RequestAsync(async (server, auth) =>
            {
                var raw = ArrayPool<byte>.Shared.Rent((int)chunk.CompressedLength);
                try
                {
                    long start = Stopwatch.GetTimestamp();
                    int length = await cdn.DownloadDepotChunkAsync(depotId, chunk, server, raw, cdnAuthToken: auth);
                    network.Record(start);
                    start = Stopwatch.GetTimestamp();
                    int written = ChunkDecoder.Process(chunk, raw.AsSpan(0, length), destination, key);
                    decode.Record(start);
                    return written;
                }
                finally { ArrayPool<byte>.Shared.Return(raw); }
            }, lane);
            success = true;
            Interlocked.Increment(ref downloads);
            Interlocked.Add(ref compressedBytes, chunk.CompressedLength);
            return count;
        }
        finally { routes.Release(lane, chunk.CompressedLength, Stopwatch.GetElapsedTime(started).TotalMilliseconds, success); }
    }

    private readonly Dictionary<string, SteamContent.CDNAuthToken> tokens = new();
    private readonly SemaphoreSlim tokenLock = new(1);

    private async Task<T> RequestAsync<T>(Func<Server, string?, Task<T>> fetch, int? lane = null)
    {
        int start = preferred;
        for (int attempt = 0; ; attempt++)
        {
            int index = (start + (lane ?? 0) + attempt) % servers.Length;
            var server = servers[index];
            string host = server.Host!;
            string? auth = null;
            lock (tokens)
                if (tokens.TryGetValue(host, out var saved) && saved.Expiration > DateTime.UtcNow.AddSeconds(30))
                    auth = saved.Token;

            try
            {
                T result;
                try { result = await fetch(server, auth); }
                catch (SteamKitWebRequestException e) when (e.StatusCode == HttpStatusCode.Forbidden && auth == null)
                {
                    await tokenLock.WaitAsync();
                    try
                    {
                        SteamContent.CDNAuthToken? current;
                        lock (tokens) tokens.TryGetValue(host, out current);
                        if (current == null || current.Expiration <= DateTime.UtcNow.AddSeconds(30))
                        {
                            current = await steam.GetHandler<SteamContent>()!.GetCDNAuthToken(appId, depotId, host);
                            if (current.Result != EResult.OK)
                                throw new UnauthorizedAccessException($"CDN access denied ({current.Result}).");
                            lock (tokens) tokens[host] = current;
                        }
                        auth = current.Token;
                    }
                    finally { tokenLock.Release(); }
                    result = await fetch(server, auth);
                }
                if (lane == null) preferred = index;
                return result;
            }
            catch (Exception e) when (attempt < 2 && IsTransient(e))
            {
                await Task.Delay(TimeSpan.FromMilliseconds(300 << attempt));
            }
        }
    }

    private static bool IsTransient(Exception error) => error switch
    {
        SteamKitWebRequestException web => (int?)web.StatusCode >= 500 || web.StatusCode == HttpStatusCode.RequestTimeout,
        IOException or HttpRequestException or TaskCanceledException => true,
        _ => false
    };

    public void Dispose()
    {
        CryptographicOperations.ZeroMemory(key);
        tokenLock.Dispose();
        Console.WriteLine($"Depot {depotId}: {downloads} chunks, {compressedBytes:N0} compressed payload bytes (successful requests). " +
            $"p50/p95/p99 ms network {network}, decode {decode}.");
    }
}
