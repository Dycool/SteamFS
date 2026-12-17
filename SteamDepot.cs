using System.Net;
using System.Security.Cryptography;
using QRCoder;
using SteamKit2;
using SteamKit2.Authentication;
using SteamKit2.CDN;

namespace SteamFS;

// One session, one pinned public-branch manifest, one reusable CDN client.
internal sealed class SteamDepot(uint appId, uint depotId) : IDisposable
{
    private readonly SteamClient steam = new();
    private readonly CancellationTokenSource stop = new();
    private Client? cdn;
    private Server[] servers = [];
    private byte[] key = [];
    private int preferred;
    private long downloads, compressedBytes;

    public async Task<DepotManifest> ConnectAsync(bool qr)
    {
        if (qr && Console.IsOutputRedirected)
            throw new InvalidOperationException("QR login requires an interactive terminal.");
        Console.WriteLine(qr ? "Connecting to Steam..." : "Connecting to Steam anonymously...");
        steam.Connect();
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(qr ? 180 : 45));
        while (true)
        {
            switch (await steam.WaitForCallbackAsync(timeout.Token))
            {
                case SteamClient.ConnectedCallback:
                    if (qr) await SignInAsync(timeout.Token);
                    else steam.GetHandler<SteamUser>()!.LogOnAnonymous();
                    continue;
                case SteamClient.DisconnectedCallback:
                    throw new IOException("Steam disconnected before login.");
                case SteamUser.LoggedOnCallback login:
                    if (login.Result != EResult.OK)
                        throw new IOException($"Steam login failed ({login.Result}).");
                    break;
                default:
                    continue;
            }
            break;
        }

        _ = DrainCallbacksAsync(stop.Token);
        Console.WriteLine($"Resolving app {appId}, depot {depotId}...");
        var apps = steam.GetHandler<SteamApps>()!;
        var tokens = await apps.PICSGetAccessTokens(appId, null);
        tokens.AppTokens.TryGetValue(appId, out var token);
        var product = await apps.PICSGetProductInfo(new SteamApps.PICSRequest(appId, token), null);
        var info = product.Results?.SelectMany(r => r.Apps).FirstOrDefault(p => p.Key == appId).Value;
        var gid = info?.KeyValues["depots"][depotId.ToString()]["manifests"]["public"]["gid"].AsUnsignedLong();
        if (gid is null or 0)
            throw new IOException("No public manifest for this app/depot pair.");

        var access = await apps.GetDepotDecryptionKey(depotId, appId);
        if (access.Result != EResult.OK)
            throw new UnauthorizedAccessException($"Steam denied the depot key ({access.Result}).");
        key = access.DepotKey;
        var content = steam.GetHandler<SteamContent>()!;
        var code = await content.GetManifestRequestCode(depotId, appId, gid.Value);
        if (code == 0)
            throw new UnauthorizedAccessException("Steam did not authorize the manifest.");

        servers = (await content.GetServersForSteamPipe())
            .Where(s => s.Type is "CDN" or "SteamCache" && s.Protocol == Server.ConnectionProtocol.HTTPS
                && s.Host != null && s.VHost != null
                && (s.AllowedAppIds.Length == 0 || s.AllowedAppIds.Contains(appId)))
            .OrderBy(s => s.WeightedLoad).DistinctBy(s => s.Host).ToArray();
        if (servers.Length == 0)
            throw new IOException("Steam returned no eligible HTTPS content servers.");

        cdn = new Client(steam);
        var manifest = await RequestAsync((s, auth) =>
            cdn.DownloadManifestAsync(depotId, gid.Value, code, s, key, cdnAuthToken: auth));
        if (manifest.DepotID != depotId || manifest.ManifestGID != gid || manifest.FilenamesEncrypted)
            throw new InvalidDataException("Unexpected or encrypted manifest.");
        Console.WriteLine($"Manifest {gid}, {manifest.Files?.Count} entries, {manifest.TotalUncompressedSize:N0} logical bytes.");
        return manifest;
    }

    private async Task SignInAsync(CancellationToken cancellation)
    {
        var session = await steam.Authentication.BeginAuthSessionViaQRAsync(new AuthSessionDetails
        {
            DeviceFriendlyName = "SteamFS", IsPersistentSession = false
        });
        void Draw()
        {
            Console.WriteLine("Scan with Steam Guard in the Steam mobile app. Keep this QR code private.");
            using var generator = new QRCodeGenerator();
            using var data = generator.CreateQrCode(session.ChallengeURL, QRCodeGenerator.ECCLevel.L);
            using var code = new AsciiQRCode(data);
            Console.WriteLine(code.GetGraphic(1, "  ", "██"));
        }
        Console.OutputEncoding = System.Text.Encoding.UTF8;
        session.ChallengeURLChanged = Draw;
        Draw();
        var auth = await session.PollingWaitForResultAsync(cancellation);
        steam.GetHandler<SteamUser>()!.LogOn(new SteamUser.LogOnDetails
        {
            Username = auth.AccountName, AccessToken = auth.RefreshToken,
            LoginID = (uint)RandomNumberGenerator.GetInt32(1, int.MaxValue)
        });
    }

    private async Task DrainCallbacksAsync(CancellationToken cancellation)
    {
        try
        {
            while (await steam.WaitForCallbackAsync(cancellation) is not SteamClient.DisconnectedCallback) { }
            if (!cancellation.IsCancellationRequested)
                Console.Error.WriteLine("Steam session disconnected. Remount if authorization fails.");
        }
        catch (OperationCanceledException) when (cancellation.IsCancellationRequested) { }
    }

    public async Task<int> DownloadAsync(DepotManifest.ChunkData chunk, byte[] destination)
    {
        var count = await RequestAsync((s, auth) =>
            cdn!.DownloadDepotChunkAsync(depotId, chunk, s, destination, key, cdnAuthToken: auth));
        Interlocked.Increment(ref downloads);
        Interlocked.Add(ref compressedBytes, chunk.CompressedLength);
        return count;
    }

    private readonly Dictionary<string, SteamContent.CDNAuthToken> tokens = new();
    private readonly SemaphoreSlim tokenLock = new(1);

    private async Task<T> RequestAsync<T>(Func<Server, string?, Task<T>> fetch)
    {
        var start = Volatile.Read(ref preferred);
        for (int attempt = 0; ; attempt++)
        {
            int index = (start + attempt) % servers.Length;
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
                Volatile.Write(ref preferred, index);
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
        stop.Cancel();
        steam.Disconnect();
        cdn?.Dispose();
        CryptographicOperations.ZeroMemory(key);
        stop.Dispose();
        tokenLock.Dispose();
        Console.WriteLine($"CDN: {downloads} chunks, {compressedBytes:N0} compressed payload bytes (successful requests).");
    }
}
