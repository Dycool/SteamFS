using System.Runtime.InteropServices;
using Fsp;

namespace SteamFS;

// WinFsp 2.2 exposes DisableCache in FSP_FSCTL_TRANSACT_RSP.Create.Opened,
// but the managed Open callback has no parameter for that bit. Limit the
// native bridge to the verified x64 ABI and the current CREATE callback.
// https://github.com/winfsp/winfsp/blob/master/inc/winfsp/fsctl.h
internal static class HandleCache
{
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr GetModuleHandle(string name);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr GetContext();

    private static readonly GetContext? context = Resolve();
    internal static bool Supported => context != null;

    private static GetContext? Resolve()
    {
        if (RuntimeInformation.ProcessArchitecture != Architecture.X64 ||
            FileSystemHost.Version() != new Version(2, 2) ||
            Marshal.SizeOf<Fsp.Interop.FileInfo>() != 72) return null;
        var module = GetModuleHandle("winfsp-x64.dll");
        if (module == 0 || !NativeLibrary.TryGetExport(module, "FspFileSystemGetOperationContext", out var function))
            return null;
        return Marshal.GetDelegateForFunctionPointer<GetContext>(function);
    }

    internal static void Disable()
    {
        // Response header (24), two contexts (16), access mask (4), security
        // buffer descriptor (4), file info (72), file name descriptor (4).
        const int flags = 24 + 16 + 4 + 4 + 72 + 4;
        var operation = context!();
        if (operation == 0) throw new IOException("Missing WinFsp operation.");
        var request = Marshal.ReadIntPtr(operation);
        var response = Marshal.ReadIntPtr(operation, IntPtr.Size);
        if (request == 0 || response == 0 || Marshal.ReadInt32(request, 4) != 1 ||
            Marshal.ReadInt32(response, 4) != 1 || Marshal.ReadInt16(response, 2) < flags + 4 ||
            Marshal.ReadInt64(request, 8) != Marshal.ReadInt64(response, 8))
            throw new IOException("Unsupported WinFsp CREATE layout.");
        Marshal.WriteByte(response, flags, (byte)(Marshal.ReadByte(response, flags) | 1));
    }
}
