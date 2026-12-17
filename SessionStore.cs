using System.Security.Cryptography;
using System.Text.Json;

namespace SteamFS;

internal sealed class SteamLogin(string account, string token)
{
    public string Account { get; } = account;
    public string Token { get; } = token;
}

internal sealed class SessionStore(string path)
{
    public static SessionStore Current { get; } = new(Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "SteamFS", "session.bin"));

    public void Save(SteamLogin login)
    {
        byte[] plain = JsonSerializer.SerializeToUtf8Bytes(login);
        byte[] encrypted;
        try { encrypted = ProtectedData.Protect(plain, null, DataProtectionScope.CurrentUser); }
        finally { CryptographicOperations.ZeroMemory(plain); }

        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        string temporary = path + "." + Guid.NewGuid().ToString("N");
        try
        {
            File.WriteAllBytes(temporary, encrypted);
            File.Move(temporary, path, overwrite: true);
        }
        finally { File.Delete(temporary); }
    }

    public SteamLogin? Load()
    {
        if (!File.Exists(path)) return null;
        try
        {
            byte[] plain = ProtectedData.Unprotect(File.ReadAllBytes(path), null, DataProtectionScope.CurrentUser);
            try
            {
                var login = JsonSerializer.Deserialize<SteamLogin>(plain);
                if (login == null || string.IsNullOrEmpty(login.Account) || string.IsNullOrEmpty(login.Token))
                    throw new CryptographicException();
                return login;
            }
            finally { CryptographicOperations.ZeroMemory(plain); }
        }
        catch (Exception ex) when (ex is CryptographicException or JsonException)
        {
            throw new InvalidDataException("Cannot read saved session. Run SteamFS login or SteamFS logout.");
        }
    }

    public void Forget()
    {
        if (File.Exists(path)) File.Delete(path);
    }
}
