<p align="center">
  <img src="assets/steamfs.svg" alt="SteamFS" width="128" height="128">
</p>

# SteamFS

**Play games from your Steam library without installing them first!**

SteamFS mounts your Steam library as a virtual drive on Windows. Your PC runs the game and downloads the parts of each file it needs directly from Steam. SteamFS doesn't host any game files.

🎮 **Steam Library** - Browse your games and soundtracks in File Explorer or launch supported games through Steam.

🧩 **DLC** - SteamFS includes licensed Windows DLC listed in the game's public depots. Steam still checks access. Remount after changing DLC selections.

⚡ **Faster launches** - SteamFS remembers which parts of a game you read during startup and downloads them in parallel the next time you play.

🧠 **Adaptive RAM usage** - Set a RAM limit and SteamFS will lower it when your PC needs more memory. The download cache clears after you close the last game on the drive.

💾 **Local saves** - Games can write to their own folders. SteamFS keeps those changes on your PC even after you unmount the drive.

📊 **Live stats** - Keep an eye on download speed, RAM usage, active transfers and read errors.

🖥️ **System tray** - Enable **Close to tray** to keep your library mounted when you close the window. Minimize always keeps SteamFS on the taskbar.

> **[Download SteamFS](https://github.com/Dycool/SteamFS/releases/latest/download/SteamFS-windows-x64.zip)**

![SteamFS main menu](assets/dashboard.png)

---

## 🚀 Quick Start

1. Install [WinFsp](https://winfsp.dev/rel/). This lets Windows mount the virtual drive.
2. Extract the ZIP and open **SteamFS.exe**. Approve each account once with Steam Guard. SteamFS reconnects automatically while the authorization remains valid.
3. Choose **Not installed** or **All games** and click **Mount library**.
4. Once mounted, open **Library** or browse `S:\SteamLibrary\steamapps\common`.

SteamFS follows the account selected in Steam. If you switch accounts with a drive mounted, unmount it first. **Forget** removes only the selected account's SteamFS login.

### How do I launch games through Steam?

Go to **Steam → Settings → Storage → Add Drive** and select **S:**. You only need to add the drive once. Remount it in SteamFS and restart Steam so it can find your games.

- **Not installed** adds games you don't already have installed. Use this mode if you want SteamFS to start with Windows.
- **All games** lets you try streamed copies of games you already have installed. Close your games first. SteamFS may restart Steam to switch libraries and restore your local copies when you unmount.

> [!IMPORTANT]
> SteamFS is still a work in progress. Some games may load slowly or fail to launch. Workshop and anti-cheat compatibility are limited. Back up your saves before testing.

## ⚙️ Settings

Change the drive letter, RAM limit, simultaneous downloads and cache priorities before mounting. Start with the defaults. More simultaneous downloads can slow down game startup.

SteamFS saves folder indexes and launch history in `%LOCALAPPDATA%\SteamFS\metadata`. You can delete this folder while unmounted to rebuild it. **Keep the `overlays` folder** next to it. That's where SteamFS stores changes to game files, including some saves.

## 🔨 Building

Install Rust stable for Windows x64 (MSVC), Visual Studio C++ Build Tools, the Windows SDK and LLVM with libclang.

```powershell
cargo build --locked --release --bins
```

You'll find `steamfs.exe` in `target\release`.

## 🐛 Reporting Issues

[Open an issue](https://github.com/Dycool/SteamFS/issues) with the game name, SteamFS version, library mode and what happened. If a game loads slowly, include your connection speed and a screenshot of **Activity**.

## 📄 License

SteamFS is licensed under the [MIT License](LICENSE).

Steam and the Steam logo are trademarks of Valve Corporation. SteamFS is an independent project and is not affiliated with or endorsed by Valve.
