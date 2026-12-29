# Changelog

All notable changes to Handcraft are documented in this file.

## [Unreleased]

### Added
- **Model download progress & control:** the Models tab and the setup wizard show live download progress with Pause, Resume, Retry, and Cancel. Paused downloads resume from the partial file; a failed download restarts from a clean slate instead of resuming corrupt bytes.
- **GPU acceleration (Vulkan):** When a discrete GPU is detected and the Vulkan worker build (`handcraft-worker-vulkan.exe`) ships with the install, local models run on the GPU — NVIDIA, AMD, and Intel GPUs are all supported through the Vulkan backend. If the GPU worker repeatedly fails to load (for example, a missing or broken GPU driver), Handcraft falls back to the CPU worker automatically, and the Models page reports the active acceleration state.
- **Per-request throughput logging:** Every local generation request logs its tokens-per-second to the daily log file (model, action, suggestion count, token and millisecond totals, and whether the GPU worker was active), so GPU acceleration can be compared against CPU runs.
- **GPU/CPU choice for the local model:** Settings → **Local model** has a "Use GPU acceleration" toggle. Turning it off switches the local worker to the CPU build (any loaded model unloads and reloads on the CPU next time); turning it back on restores GPU inference without a restart. The Models page shows whether GPU acceleration is active, disabled in settings, or unavailable.

### Changed
- **Faster long-input processing:** the local worker now batches prompts in 2048-token chunks (up from 512) — long selections prefill ~5× faster on GPU, with no change on CPU.

## [3.0.1] - 2026-12-22

### Added
- **Configurable Hotkeys editor:** Rebind every global hotkey (except read-only `Tab`) directly in **Settings → Hotkeys** with live key capture, conflict validation, swap support, taken-key suggestions, clear/reset controls, and instant rollback on save failure.
- **Clear auto-mode & pause notices:** Distinct `on`/`off` pill notices (3 s, visible even when the pill is hidden), a clickable `"Paused here"` chip in paused apps, and an **Auto mode: On/Off** tray toggle.

### Fixed
- Auto mode notices now appear on every toggle (after the pill was hidden, while set to hidden, and over fullscreen apps).
- **Independent hotkey registration:** A shortcut taken by another app no longer disables the remaining shortcuts; failed keys are reported in a pill notice and tray status.
- Pausing an app via hotkey now syncs with an open Settings window so saving does not undo the pause.
- Popup can be dragged from any empty area; non-working window buttons removed; instruction box accepts clicks everywhere.

## [3.0.0] - 2026-12-19

### Added
- **Whole-field auto-fix & live spell underlines:** Keyboard-pause idle tracking and UIA document snapshots fix the active text field cleanly in place, alongside fast offline red underlines for misspelled words.
- **Encrypted fix history & Jump to Original:** Encrypted SQLite fix history with a dedicated **History** tab (word diffs, copy, mark, delete, paging) and `Ctrl+Alt+O` / **Original** / **Re-apply** actions on the pill.
- **Automatic storage cleaner:** Configurable cache and history cleanup with combined size limits (20-50 MB), retention rules, marked-entry protection, and bulk mark/delete controls in **Cache**.
- **Glass UI redesign & UI sounds:** Glassmorphism components, Windows 11 DWM acrylic backdrop, reduced-motion support, 10 typing + 10 loading pill animations, and pre-rendered UI sound cues.
- **Setup wizard:** Multi-step onboarding wizard shown after install (`--after-install`), on version updates ("What's new"), or when no engine is ready, including a live "Try it" step.
- **API & settings upgrades:** Live API provider model list fetching, API auto-mode consent, an `Auto` toggle chip when auto mode is off, and an explicit Save / Discard settings bar (`Ctrl+S`).

### Fixed
- Formatting and CI/test checks across `handcraft`, `handcraft-core`, and `handcraft-os`, plus curl compatibility flags and auto-fix trust/pause reliability.

## [2.0.1] - 2026-12-18

### Fixed
- Windows shell and smoke test checks, plus popup layout and quick-fix improvements.

## [0.2.0] - 2026-12-18

### Added
- **Auto mode:** after a short typing pause, the sentence you just wrote is fixed in place on the active engine. Newer typing cancels the request, the text is checked again before it is replaced, and only trustworthy edits are applied; anything bigger appears as a suggestion in the pill.
- A floating glass pill with a stitch motif: rest, checking, waking up, fixed, suggestion, setup and error states, an Undo chip, a draggable and edge-snapping position remembered per monitor, and a quiet fade while you type.
- A dotted-thread stitch drawn under fixed text, and soft synthesized sounds (off with one setting, volume adjustable).
- A first-run setup card: the model recommended for your hardware, or connect an API.
- Real API engine switching: the key is stored in the OS secret vault, connecting frees the local model, and disconnecting deletes the key.
- Settings for auto mode, API opt-in with per-app allow and block lists, sound, accent presets and hiding the pill.
- Shortcuts: `Ctrl+Alt+Z` undo, `Ctrl+Alt+H` hide or show the pill, `Ctrl+Alt+P` pause in the current app, `Tab` to accept a suggestion.
- The release workflow now publishes a GitHub release with the installer, the portable zip and SHA-256 checksums.

### Changed
- Without a model or API, Handcraft says so and offers setup instead of claiming the text looks fine.
- API keys and text are sent to `curl` over stdin, so they never appear in the process list.
- The model catalog is a clean user-facing list.
- The README privacy section now describes the API option honestly.

### Fixed
- The popup no longer shows "No spelling mistakes found" when no engine is available.

## [0.1.0] - 2026-12-16

### Added
- Private, offline writing assistant for Windows, macOS, and Linux.
- Global hotkey (`Ctrl+Alt+Space`) popup with Fix, Rewrite by instruction, and Improve prompt.
- Encrypted local SQLite suggestion cache (XChaCha20-Poly1305 + OS secret vault).
- Model manager with resumable SHA-256-verified downloads, local GGUF import, and hardware-based recommendations.
