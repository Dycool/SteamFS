using SteamKit2;

namespace SteamFS;

internal delegate Task<int> DownloadChunk(DepotManifest.ChunkData chunk, byte[] destination);
internal sealed record MountedDepot(DepotManifest Manifest, DownloadChunk Download);

internal sealed record Game(uint Id, string Title)
{
    public string Folder
    {
        get
        {
            var invalid = Path.GetInvalidFileNameChars();
            var name = new string(Title.Select(c => invalid.Contains(c) ? '_' : c).ToArray()).Trim(' ', '.');
            if (name.Length > 100)
                name = name[..(char.IsHighSurrogate(name[99]) ? 99 : 100)];
            if (name.Length == 0) name = "App";
            return $"{name} [{Id}]";
        }
    }

    public byte[] Shortcut => System.Text.Encoding.ASCII.GetBytes(
        $"[InternetShortcut]\r\nURL=steam://rungameid/{Id}\r\n");

    public static bool IsWindowsBaseDepot(KeyValue depot)
    {
        var config = depot["config"];
        string? os = config["oslist"].Value;
        return (string.IsNullOrWhiteSpace(os) ||
                os.Split(',', StringSplitOptions.TrimEntries).Contains("windows", StringComparer.OrdinalIgnoreCase))
            && config["osarch"].Value is null or "" or "64"
            && config["language"].Value is null or "" or "english"
            && !config["lowviolence"].AsBoolean()
            && depot["dlcappid"].AsUnsignedInteger() == 0
            && depot["depotfromapp"].AsUnsignedInteger() == 0;
    }
}
