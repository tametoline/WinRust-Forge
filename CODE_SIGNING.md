# Code Signing Policy

**Status:** WinRust-Forge releases are **currently unsigned** while our application to the SignPath Foundation is in progress, so Windows SmartScreen may warn on first run. Once accepted, all official releases built by GitHub Actions will be signed under this policy:

> Free code signing provided by [SignPath.io](https://about.signpath.io/), certificate by [SignPath Foundation](https://signpath.org/)

## Team Roles

| Role | Who |
|---|---|
| Committers (write access) | [tametoline](https://github.com/tametoline) |
| Reviewers (external pull requests) | [tametoline](https://github.com/tametoline) |
| Approvers (each signing request) | [tametoline](https://github.com/tametoline) |

## Build and Signing Process

- All signed release binaries (`rust-explorer.exe`, `photoview.exe`, `player.exe`, and `WinRust-Forge-Setup-*.exe`) are built strictly from tagged commits in this public repository on GitHub-hosted `windows-latest` runners via [`.github/workflows/release.yml`](.github/workflows/release.yml).
- Unsigned build artifacts are uploaded via `actions/upload-artifact` and submitted to SignPath via `signpath/github-action-submit-signing-request` with manual approver sign-off before publication to GitHub Releases.

## Privacy Policy

WinRust-Forge collects **no telemetry, analytics, crash reports, or user accounts**. It connects to the network only for optional update checks:

| When | Where | What for |
|---|---|---|
| The installer window opens, or the hourly update checker runs (when enabled) | GitHub (`github.com/tametoline/WinRust-Forge/releases`) | Reads the Ed25519-signed `manifest.txt` / `manifest.sig` to check whether a newer release exists |
| You accept an update notification or enable automatic updates | GitHub (`github.com/tametoline/WinRust-Forge/releases`) | Downloads the SHA-256-verified installer from the release assets |

Update checking can be set to **Notify only** (default), **Automatic**, or **Off** in the installer UI (or via CLI `WinRust.exe autoupdate off`). As with any HTTPS request, GitHub receives your IP address subject to the [GitHub Privacy Statement](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement).

## System Changes and Removal

- WinRust-Forge installs only standalone user-facing applications (`rs-files.exe`, `photoview.exe`, `player.exe`) under `C:\Program Files\`, optional per-user "Open with" file associations, and an optional per-user default folder handler (`HKCU\Software\Classes\{Directory,Folder,Drive}\shell\open\command`).
- It **never** replaces the Windows taskbar or shell (`explorer.exe`), **never** modifies `Image File Execution Options`, and **never** removes built-in Windows apps.
- Every installed component and registry change can be cleanly undone from **Windows Settings → Apps → Installed apps → WinRust-Forge** or from the installer's **Remove all** button.
