using Microsoft.Win32;
using SteamKit2;

namespace SteamFS;

internal static class LocalCatalog
{
    public static HashSet<uint> AppIds()
    {
        const string key = @"HKEY_CURRENT_USER\Software\Valve\Steam";
        string steam = Registry.GetValue(key, "SteamPath", null) as string
            ?? throw new IOException("Start the Steam desktop client first.");
        var ids = new HashSet<uint>();
        if (Registry.GetValue(key + @"\ActiveProcess", "ActiveUser", null) is int user && user != 0)
        {
            string cache = Path.Combine(steam, "userdata", unchecked((uint)user).ToString(), "config", "librarycache");
            if (Directory.Exists(cache))
                foreach (string path in Directory.EnumerateFiles(cache, "*.json"))
                    if (uint.TryParse(Path.GetFileNameWithoutExtension(path), out var id) && id is > 0 and < int.MaxValue)
                        ids.Add(id);
        }

        // Include locally installed titles even if they have no per-user library cache entry.
        var folders = KeyValue.LoadAsText(Path.Combine(steam, "steamapps", "libraryfolders.vdf"));
        if (folders != null)
            foreach (var app in folders.Children.SelectMany(folder => folder["apps"].Children))
                if (uint.TryParse(app.Name, out var id) && id != 0) ids.Add(id);
        return ids;
    }
}
