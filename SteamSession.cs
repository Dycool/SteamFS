using System.Collections.Concurrent;
using System.Security.Cryptography;
using QRCoder;
using SteamKit2;
using SteamKit2.Authentication;
using SteamKit2.CDN;
using SteamKit2.Internal;

namespace SteamFS;

internal sealed class SteamSession : IDisposable
{
    private readonly SteamClient steam = new();
    private readonly CancellationTokenSource stop = new();
    private readonly ConcurrentBag<SteamDepot> opened = new();
    private Client cdn = null!;
    public string Profile { get; private set; } = "anonymous";

    public async Task ConnectAsync(bool qr, SteamLogin? saved = null, bool remember = false)
    {
        SteamLogin? loginData = saved;
        if (qr && Console.IsOutputRedirected)
            throw new InvalidOperationException("QR login requires an interactive terminal.");
        Console.WriteLine(qr || saved != null ? "Connecting to Steam..." : "Connecting to Steam anonymously...");
        steam.Connect();
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(qr ? 180 : 45));
        while (true)
        {
            switch (await steam.WaitForCallbackAsync(timeout.Token))
            {
                case SteamClient.ConnectedCallback:
                    if (qr) loginData = await SignInAsync(remember, timeout.Token);
                    var user = steam.GetHandler<SteamUser>()!;
                    if (loginData == null) user.LogOnAnonymous();
                    else user.LogOn(new SteamUser.LogOnDetails
                    {
                        Username = loginData.Account, AccessToken = loginData.Token,
                        ShouldRememberPassword = remember || saved != null,
                        LoginID = (uint)RandomNumberGenerator.GetInt32(1, int.MaxValue)
                    });
                    continue;
                case SteamClient.DisconnectedCallback:
                    throw new IOException("Steam disconnected before login.");
                case SteamUser.LoggedOnCallback login:
                    if (login.Result != EResult.OK)
                        throw new IOException($"Steam login failed ({login.Result})." +
                            (saved != null ? " Run SteamFS login to renew the session." : ""));
                    if (remember && qr) SessionStore.Current.Save(loginData!);
                    if (loginData != null) Profile = steam.SteamID!.ConvertToUInt64().ToString();
                    break;
                default:
                    continue;
            }
            break;
        }

        _ = DrainCallbacksAsync(stop.Token);
        cdn = new Client(steam);
    }

    private async Task<SteamLogin> SignInAsync(bool remember, CancellationToken cancellation)
    {
        var session = await steam.Authentication.BeginAuthSessionViaQRAsync(new AuthSessionDetails
        {
            DeviceFriendlyName = "SteamFS", IsPersistentSession = remember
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
        return new SteamLogin(auth.AccountName, auth.RefreshToken);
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

    public async Task<Game[]> LocalGamesAsync()
    {
        var games = new List<Game>();
        var apps = steam.GetHandler<SteamApps>()!;
        // Resolve names in small batches without holding full product data for the library.
        foreach (var batch in LocalCatalog.AppIds().Chunk(40))
        {
            var requests = batch.Select(id => new SteamApps.PICSRequest(id));
            var products = await apps.PICSGetProductInfo(requests, []);
            if (products.Results == null) continue;
            foreach (var (id, info) in products.Results.SelectMany(r => r.Apps))
            {
                var common = info.KeyValues["common"];
                if (common["type"].Value?.ToLowerInvariant() is "game" or "demo" or "mod" or "application")
                    games.Add(new Game(id, common["name"].Value ?? ""));
            }
        }
        if (games.Count == 0) throw new IOException("No local games found. Start Steam or use library with --qr.");
        return games.DistinctBy(g => g.Id).ToArray();
    }

    public async Task<Game[]> GamesAsync()
    {
        var player = steam.GetHandler<SteamUnifiedMessages>()!.CreateService<Player>();
        var result = await player.GetOwnedGames(new CPlayer_GetOwnedGames_Request
        {
            steamid = steam.SteamID!.ConvertToUInt64(), include_appinfo = true,
            include_played_free_games = true, include_free_sub = true,
            include_family_licenses = true, skip_unvetted_apps = false
        });
        if (result.Result != EResult.OK)
            throw new IOException($"Steam library request failed ({result.Result}).");
        return result.Body.games.Where(g => g.appid > 0).DistinctBy(g => g.appid)
            .Select(g => new Game((uint)g.appid, g.name ?? "")).ToArray();
    }

    private async Task<KeyValue> DepotsAsync(uint appId)
    {
        var apps = steam.GetHandler<SteamApps>()!;
        var tokens = await apps.PICSGetAccessTokens(appId, null);
        tokens.AppTokens.TryGetValue(appId, out var token);
        var product = await apps.PICSGetProductInfo(new SteamApps.PICSRequest(appId, token), null);
        var info = product.Results?.SelectMany(r => r.Apps).FirstOrDefault(p => p.Key == appId).Value;
        return info?.KeyValues["depots"] ?? throw new IOException($"No depot metadata for app {appId}.");
    }

    public async Task<MountedDepot> OpenAsync(uint appId, uint depotId)
    {
        var depots = await DepotsAsync(appId);
        return await OpenAsync(appId, depotId, depots[depotId.ToString()]["manifests"]["public"]["gid"].AsUnsignedLong());
    }

    private async Task<MountedDepot> OpenAsync(uint appId, uint depotId, ulong gid)
    {
        Console.WriteLine($"Resolving app {appId}, depot {depotId}...");
        var depot = new SteamDepot(steam, cdn, appId, depotId);
        opened.Add(depot);
        return new MountedDepot(await depot.LoadAsync(gid), depot.DownloadAsync);
    }

    public async Task<List<MountedDepot>> OpenGameAsync(uint appId)
    {
        var depots = await DepotsAsync(appId);
        var candidates = new List<(uint Id, ulong Gid)>();
        foreach (var item in depots.Children)
        {
            if (!uint.TryParse(item.Name, out uint id) || !Game.IsWindowsBaseDepot(item)) continue;
            ulong gid = item["manifests"]["public"]["gid"].AsUnsignedLong();
            if (gid == 0) continue;
            candidates.Add((id, gid));
        }
        // Keep Valve's mount order even if a later manifest finishes first.
        using var limit = new SemaphoreSlim(4);
        async Task<MountedDepot?> Resolve(uint id, ulong gid)
        {
            await limit.WaitAsync();
            try { return await OpenAsync(appId, id, gid); }
            catch (UnauthorizedAccessException)
            {
                Console.Error.WriteLine($"Skipping restricted depot {id} for app {appId}. Files may be incomplete.");
                return null;
            }
            finally { limit.Release(); }
        }
        var results = await Task.WhenAll(candidates.Select(item => Resolve(item.Id, item.Gid)));
        var selected = results.OfType<MountedDepot>().ToList();
        if (selected.Count == 0) throw new IOException($"No supported Windows base depots for {appId}.");
        return selected;
    }

    public void Dispose()
    {
        stop.Cancel();
        steam.Disconnect();
        cdn?.Dispose();
        foreach (var depot in opened) depot.Dispose();
        stop.Dispose();
    }
}
