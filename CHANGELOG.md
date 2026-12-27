# Changelog

All notable changes to Trawl are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the release
workflow pulls the matching `## [version]` section into each GitHub Release.

## [Unreleased]

- **The Mac download is notarized too** — Apple had checked the app but not the `.dmg` it comes in, so macOS could warn you when you opened it. Now both are checked.

## [0.6.2]

- **An unfinished Google sign-in no longer counts as signed in** — if you started signing in to Google Drive and didn't finish, Trawl acted as if you had, and your next Drive link failed with "Google authorization failed — reconnect". Now Trawl asks you to sign in, and automatic checks of your Drive folders wait until you do. "Check now" still tries.
- **"Sync all now" no longer skips pCloud folders** — the tray's "Sync all now" did nothing while Google Drive wasn't signed in. It now skips only the Drive folders.
- **The Linux AppImage works with newer graphics drivers** — on systems with a recent Mesa, such as Arch, the window crashed a few seconds after opening and kept reloading. The AppImage now uses your system's own Wayland libraries.
- **Redrawn jellyfish** — the logo and app icon are now a dot-matrix jellyfish, and it moves on the welcome screen.

## [0.6.1]

- **No Google token in the log** — signing in to Google Drive no longer writes the new sign-in token to Trawl's output, where a launcher that keeps a log would have saved it in plain text.
- **Pasting a link no longer crashes Trawl on Linux** — WebKitGTK 2.54 crashes inside its own paste handling. On Linux, Ctrl+V and Shift+Insert in the link field now read the clipboard without going through WebKit, and the field's right-click menu is off.
- **"Checking…" instead of a stuck 0%** — while Trawl is still looking for new and changed files, a folder now says "Checking…" rather than "Copying · 0%", and the copy screen does the same.

## [0.6.0]

- **Trawl's own Google sign-in** — Trawl now signs in to Google Drive as itself instead of through rclone's shared login, which Google is retiring. It asks only to read your Drive. If you were already signed in, Home and Settings ask you to sign in once more; your folders and copied files stay as they are.
- **Real Drive folder names** — Drive folders now show their name from Google Drive instead of "Drive folder". Folders you already added that still say "Drive folder" get their real name the next time Trawl starts. Only the label changes; the folder on your computer keeps its name.

## [0.5.0]

- **New logo** — a black-and-white jellyfish replaces the teal grid, matching the app's look. It's the app icon on every platform, a simplified version keeps it clear at small sizes, and it's the mark next to "Trawl" in the app's header.
- **Updates show up on Home** — Trawl now checks for a new version every day while it runs, not just when it starts. When one is out, Home says "Trawl X is available · Install"; Install downloads it and restarts the app. Settings has a "Check again" link to check by hand.
- **Cleaner title bar on macOS** — the window no longer shows "Trawl" in its title bar, and the bar takes the app's white background.

## [0.4.1]

- **Signed and notarized on macOS** — Trawl is now signed with a Developer ID and notarized by Apple, so it opens like any other app. No more "Trawl is damaged" warning and no need to clear the quarantine flag.
- Includes everything from 0.4.0 below, which was never published on its own.

## [0.4.0]

- **Settings, grouped** — Settings is split into Updates, Storage, Accounts and App. Storage now shows how much space your folders take and how much is free on the disk. App adds "Open Trawl when I log in".
- **Browse a folder's files** — each folder's screen now lists what has been copied. Click a subfolder to go into it, use the path above the list to go back up, and click a file to open it in its default app. An icon next to the path opens the folder you're looking at in your file manager.
- **New "Paper" look** — the dark dashboard, sidebar and two-tree composer are replaced by one calm column: paste a Google Drive or pCloud folder link, check the preview, and start copying. Folders live in a plain list with one status line each; problems get their own card with a one-click fix; each folder has a detail screen, and a live Copying screen replaces the run log. Settings are collected on a single page.
- **Skip shortcuts fix** — a folder that loops back on itself now offers "Skip shortcuts and try again" instead of a bare error.
- **"Stop syncing" keeps your files** — it only removes the folder from Trawl; files already copied stay on your computer.
- **Existing manual folders read "Paused"** — folders that had automatic checks off now show as Paused after upgrading; "Resume" turns checks back on.
- **Rides out a slow network share** — a destination that stops responding for a few seconds no longer fails the sync; Trawl now waits up to 45 seconds before calling it unreachable.
- **The window stays responsive on a stalled share** — reading or writing the library no longer freezes the window while a network share hangs.
- **A blank window recovers by itself** (Linux) — if the window's renderer crashes, Trawl reloads it instead of staying blank until restart.

## [0.3.0]

- **Survives a dropped destination** — if the destination volume disconnects mid-sync, Trawl now stops the run and reports a mount problem. Before, rclone saw an empty folder and started copying the whole library again. A disk that was ejected uncleanly and left an empty `/Volumes/<name>` folder behind is also treated as missing now, so a sync can't quietly fill up your internal drive.
- **Protect edits** — a new per-mapping toggle that keeps your changes to synced files. A file you edited locally is never overwritten by an older copy from the source, and if the source copy is newer, your version is moved to a hidden backup folder instead of being lost.
- **Open destination folder** — open a mapping's local folder in Finder/Explorer from its dashboard card or the Run view. Clicking the destination path works too.
- **Clearer failure messages** — a failed run's card now says why it failed in one complete sentence, instead of "see errors above" with no log in sight.

## [0.2.0]

- **In-app updater** — Trawl now checks GitHub Releases on launch and the sidebar shows an **"↑ Update to vX"** button that downloads, verifies, installs, and relaunches into the new version. Also surfaces checking / up-to-date / re-check states. (This is the first release that can auto-update; installs from here forward stay current in-app.)

## [0.1.0]

Initial release.

- Sync **Google Drive** (folder link/ID or *Shared with me*) and **pCloud** public links into a local library via `rclone copy` — additive, never deletes at the destination.
- Live per-run progress (percent, bytes, files, speed, ETA) streamed from the Rust backend.
- Per-mapping **auto-sync** on an interval, **Cancel / Retry / Delete**, and a persisted last-run status with a clear error banner.
- **Folder-loop guard** that stops a source which recurses forever, plus a per-Drive-mapping **Skip shortcuts** toggle that ignores Google Drive shortcuts to copy through the loop.
- Destination **containment** (no escaping the library root) and a one-time Google Drive OAuth connect.
