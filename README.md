<p align="center">
  <img src="assets/steamfs.svg" alt="SteamFS" width="128">
</p>

# SteamFS

**Play games from your Steam library without installing them first.**

SteamFS mounts your library as a virtual drive on Windows. Your PC runs the game and streams the files it needs directly from Steam into RAM.

[Download SteamFS for Windows x64](https://github.com/Dycool/SteamFS/releases/latest/download/SteamFS-windows-x64.zip)

![SteamFS dashboard](assets/dashboard.png)

## How to use

1. Install [WinFsp](https://winfsp.dev/rel/), extract the ZIP and open **SteamFS.exe**.
2. Sign in with Steam Guard and click **Mount library**.
3. Open **Library** to browse your games. To launch through Steam, add the drive in **Steam → Settings → Storage** once, then remount it and restart Steam.

**Not installed** skips games already on your PC. **All games** also includes installed games and may restart Steam to switch between local and streamed copies.

> [!NOTE]
> SteamFS is a work in progress. Some games and anti-cheat systems may not work. Loading times depend on your connection. Back up your saves before testing.
