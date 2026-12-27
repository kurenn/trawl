# Decisions

Dated, evidenced decision log. One entry per decision that future work needs to
know about before it changes the same area. Not a changelog. Each entry cites
its evidence so a later reader can check that it still holds.

## Entry format

```
## YYYY-MM-DD — <short decision title>

- **Decision:** <what was decided>
- **Why:** <the rationale>
- **Scope:** <files/paths/subsystems>
- **Evidence:** <commit sha, PR #, or two independent signals>
- **Status:** active | superseded by <link/date>
```

## 2026-07-21 — Copy only; never delete at the destination

- **Decision:** Every transfer is an additive `rclone copy`. Trawl never prunes
  the destination, never pushes, and never does two-way sync.
- **Why:** Users mirror folders other people share. A two-way or mirroring sync
  could wipe their local files.
- **Scope:** `crates/trawl-core/src/rclone.rs`, product copy (README, `docs/index.html`).
- **Evidence:** README "Why Trawl?" and "Out of scope"; CHANGELOG 0.1.0.
- **Status:** active

## 2026-07-21 — Bundle rclone as a Tauri sidecar

- **Decision:** rclone ships inside the app via `externalBin`, fetched per
  target by `scripts/fetch-rclone.sh`. The backend resolves the bundled binary
  first and falls back to PATH.
- **Why:** Installed apps need nothing else installed.
- **Scope:** `src-tauri/tauri.conf.json`, `scripts/fetch-rclone.sh`, CI and release workflows.
- **Evidence:** commit 2fa0a7e (explicit rationale).
- **Status:** active

## 2026-07-21 — Website is one static page served from `main:/docs`

- **Decision:** The site is a hand-written `docs/index.html` with its images
  next to it, published by GitHub Pages (legacy build, branch `main`, path
  `/docs`). No site generator. Since #10 it uses the app's Paper tokens.
- **Why:** One page with no build step. Matching the app keeps the screenshots
  and the page consistent.
- **Scope:** `docs/index.html`, `docs/*.webp|png|jpg`.
- **Evidence:** commits 2241642, a9df4e6 (#10); `gh api repos/kurenn/trawl/pages`.
- **Status:** active

## 2026-10-05 — Split shared logic into `trawl-core`; keep `trawl-cli` GUI-free

- **Decision:** rclone, store, locks and schedule logic live in
  `crates/trawl-core`. The headless `trawl-cli` must not depend on
  tauri/gtk/webkit/wry, and CI enforces this.
- **Why:** Headless and Omarchy setups run on servers and tiling WMs without a
  desktop.
- **Scope:** `crates/`, `.github/workflows/ci.yml`.
- **Evidence:** commit 9033d9b and PR #4; CI GUI-dep gate; README "Headless / Omarchy".
- **Status:** active

## 2026-10-05 — App and CLI share data and cross-process run locks

- **Decision:** The CLI uses the app's data directory and run locks. A mapping
  never runs twice at once, and `mappings.json` writes are serialized across
  processes. `last_status` is written only when a run ends. "Running" comes
  from the lock.
- **Why:** Lets the desktop app and the systemd timer run side by side safely.
- **Scope:** `crates/trawl-core/src/locks.rs`, `store.rs`, frontend status logic.
- **Evidence:** commit 7813934; README; `docs/dev-loop-learnings/2026-11-11-ui-redesign.md`.
- **Status:** active

## 2026-11-12 — Sign and notarize macOS builds with a pinned Developer ID

- **Decision:** Release builds are signed and notarized. The signing identity
  and team ID are pinned in `release.yml`.
- **Why:** Stops the "Trawl is damaged" quarantine warning, and the pin means a
  build can't pick another team's certificate.
- **Scope:** `.github/workflows/release.yml`, install copy in README and `docs/index.html`.
- **Evidence:** commit 9c8686e (#11), CHANGELOG 0.4.1.
- **Status:** active

## 2026-12-24 — Signed out only on positive evidence of an unfinished sign-in

- **Decision:** When a Drive remote is picked, Trawl reports it as signed out
  only if its readable config section shows no usable token or other sign-in
  setting, or, in a build with Trawl's own client, a token with no `client_id`;
  a usable token with a person's own `client_id` stays connected. An unreadable
  config dump or an environment-supplied sign-in leaves the remote connected.
  Nothing is checked with Google, so a revoked sign-in still counts. While
  signed out, automatic checks and the tray's "Sync all now" skip Drive folders
  but still copy pCloud folders. "Check now" and `trawl-cli sync` still try.
- **Why:** A probe failure must not sign out someone whose setup works, while a
  missing sign-in must not look like a working one.
- **Scope:** `crates/trawl-core/src/rclone.rs` (`detect_connection`,
  `remote_config`, `sign_in_reason`, `auth_env_set`), its app and CLI callers,
  and `src-tauri/src/tray.rs`.
- **Evidence:** An isolated reproduction with bundled rclone 1.75.1 listed a
  tokenless section, but listing a folder failed with "empty token found";
  `sync_due_skips_drive_when_sign_in_is_unfinished` fails with the updated
  `cli.rs` on 6c35f04 and passes with the fix.
- **Status:** active

## 2026-12-27 — Notarize the `.dmg`, not only the app

- **Decision:** After Tauri builds and uploads, `release.yml` notarizes and
  staples the `.dmg`, replaces the uploaded copy, then checks the app and the
  `.dmg`. Publish a draft only if the whole run is green; otherwise delete it,
  because files are uploaded before they are checked.
- **Why:** Tauri notarizes the app but only signs the `.dmg` around it, and
  Gatekeeper rejects that `.dmg` as "Unnotarized Developer ID".
- **Scope:** `.github/workflows/release.yml`.
- **Evidence:** `spctl` and `stapler` on the published v0.6.2 `.dmg`; the same
  steps in kurenn/trove#22.
- **Status:** active
