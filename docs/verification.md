# Verification status

Record of checks run so far, and checks still open. See the [README](../README.md) for usage.

## Gate

Standard macOS checks: `cargo test --all-targets`, `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `./scripts/check-install.sh`, and the signed release bundle build (`./scripts/package-macos.sh`).

After `cargo build`, run `python3 scripts/check-macos-fullscreen.py` on macOS to check the reminder above a temporary native full-screen test app. The test app reactivates as the popup appears; it must be the frontmost app when sampled after `READY` and again during the countdown. The check also verifies the reminder stays above the same full-screen Space and preserves its full countdown. It closes both test processes automatically. Run native GUI checks outside a filesystem sandbox that blocks macOS window services.

## Verified on macOS

### Keyboard

- Unit tests cover the one-second boundary, early and delayed events, initially held keys, repeated presses, START ordering, and egui Enter/Space never activating a button.
- The native full-screen check passed with the current focus model: the background test app was frontmost when sampled after `READY` and during the countdown. It does not inject keys, so actual key delivery remains a manual check.
- Native Carbon registration, duplicate-registration failure cleanup, release, and re-registration were exercised without Accessibility permission.
- The focus and mouse-ordering overrides replace methods on the window's and view's existing classes instead of swapping in a subclass, which keeps AppKit's KVO class identity. The full-screen check runs against this code.
- Direct OS keyboard-event injection and screen recording were unavailable under the macOS permissions used.

### Reminder window

- The packaged overlay covered the built-in display, including the menu bar and Dock, and AeroSpace did not list it as a tiled window.
- The user confirmed centered content, twelve visible postpone choices, Skip, Postpone, and a usable reminder when its image was missing.
- Regression tests cover Skip hover and pressed styling, the initial Skip highlight (requested once, after START), centering 1–12 postpone choices at four widths, equal text placement with and without an image, and scrolling back to the top while Skip stays highlighted. Mouse movement and transient native-focus updates preserve the selection ring.
- Transparency tests cover defaults, validation, snapshot propagation, alpha conversion, and reload preserving an active break's settings.
- Isolated test builds captured the reminder's own render buffer at 2× Retina scale and exercised egui input; the no-image, contain, cover, and missing-image/twelve-choice layouts were inspected. Controlled pointer-movement/focus-update captures kept an identical Skip outline and verified background alpha at 0%, 35%, 50%, 100%, and the omitted 15% default, with opaque foreground controls.
- Secondary-display recovery has a readiness regression test.

### Menu and timer

- A native menu smoke check confirmed Restart Timer placement and action routing, reload preserving the countdown, restart preserving pause, and active-break/quitting guards.
- The packaged menu's Pause, Resume, Reload Config, Open Config, and Quit actions were checked manually.
- A one-minute parent run showed a reminder; choosing 10 min changed the menu to a next break in about 10 min.
- An isolated native check verified all twelve Increase Timer choices, additive selections, reload updates, invalid-reload preservation, paused additions, and active-break/quitting guards.
- Take Break Now from a paused timer launched a real one-second overlay, completed its READY/START/ELAPSED flow, and resumed a full running interval.
- The menu-bar icon stays static with an empty title while the dropdown status advances from **Next break in 1:00** to **0:59** to **0:58**. A probe holding the dropdown open in native menu-tracking mode saw the status advance from **1:00** to **0:58** over 2.25 seconds.
- An idle snapshot showed 0.0% CPU, about 46 MiB resident memory, and no AeroSpace-managed parent window.
- Today stats: unit tests cover counts, streak, rest time, the local-midnight reset, failures and rejected outcomes not counting, and an action read at 23:59:58 but processed after midnight counting for the earlier day. A macOS unit test posts the calendar-day-changed notification and sees the observer run once. An isolated debug run with a temporary home completed a real two-second break with no logged errors.
- Today rows are enabled so macOS does not gray them out: the label uses the secondary label color, the value the normal menu color, and clicks are ignored. The submenu's slight overlap with the main menu comes from AppKit's submenu placement (muda only calls `setSubmenu`), so it stays.
- Not yet observed: the Today submenu text and row colors in the native menu (the probe terminal lacks Accessibility access), its refresh when the menu opens, and Apple posting the day-changed notification at a real midnight or wake.

### Startup and failure recovery

- Seven native-menu assertions covered startup fallback and failure feedback.
- A packaged parent using a temporary home survived invalid YAML, kept `--check-config` strict, reported a killed test overlay, and launched the next break after 60.2 seconds.

### Installation

- `./scripts/check-install.sh` checks macOS/Linux installation layouts in temporary homes, including running-app refusal, registration data, settings preservation, repeat install/uninstall, interrupted macOS replacement rollback, and the absence of an unbounded LaunchAgent stderr redirect.
- A temporary packaged macOS copy passed native parent launch, duplicate prevention, refusal to uninstall while running, and restart after process exit.

### Media pause

- Tests cover YAML defaults and invalid values, launch-time settings, duplicate/stale readiness, command errors and timeouts, and macOS automation against simulated apps/tabs, including an unresponsive background tab. Native-first ordering and the Chromium tab-id re-check have regression checks.
- The helper compiles against the Safari, Chrome, and Vivaldi scripting dictionaries.
- A headless Chrome check with a fresh temporary profile paused a playing top-level media element and a same-origin iframe player while keeping an already-paused element paused.
- A live Vivaldi check reproduced disabled JavaScript permission and a background-tab timeout. After enabling permission, it paused two muted test players across a page and a same-origin iframe, preserved an already-paused player, and scanned two windows in about three seconds. With the active-tab-first update, it paused the active test media in about 100 ms and the full scan took 1.6 seconds instead of 3.0. These timings describe that test run, not a latency guarantee. Temporary test windows and servers were removed afterward.

### Logging

- Integration tests in `tests/logging.rs` run the binary from unrelated working directories with stderr discarded and verify startup/config/overlay errors, structured records, append across restarts, and expired-file cleanup. Concurrent processes keep complete records and respect the daily cap. The blocked-log-directory test captures stderr to assert the fallback diagnostic.
- Unit tests in `src/logging.rs` cover the exact 30-day cutoff, rollover without restart, the daily 1 MiB cap with sequential writes, complete records across concurrent threads, absolute macOS/Linux paths, and panic logging before process exit.

## Linux

- The whole crate, including the X11 keyboard backend and Linux media module, passes `cargo clippy --all-targets -- -D warnings` for `aarch64-unknown-linux-gnu` using a nightly toolchain with `-Zbuild-std` and a `RUSTC_WRAPPER` that adds `-Zcrate-attr=feature(cfg_select)` when compiling eframe. This is a typecheck only.
- The X11 keyboard backend has a request-order regression test, which has not run on Linux.
- A complete Linux build, the Linux test suite, and a live X11 tray/overlay check have **not** run. The current Mac has no X11 session; macOS checks cannot establish X11 behavior.

## Still open

- Linux: complete build and tests, live X11 tray/overlay, a live MPRIS session, and dmenu discovery.
- Sleep/wake behavior during an interval and during a visible break, including that Rested excludes sleep and that a paused app slept across midnight shows an empty Today on wake.
- Linux Today reset at local midnight in a live X11 session.
- Multiple monitors, including secondary-display recovery and monitor disconnects. Failures inside eframe's native child-window creation remain outside that recovery.
- Workspace switching and scrolling on a shorter display.
- Actual key delivery to the underlying app (real hardware typing), background clicks, and modified/lock-key combinations while the reminder is visible.
- Login-job loading, logout/reboot startup, and Spotlight/Raycast discovery of a real installation.
- Automation-grant persistence after rebuilding or reinstalling.
- A live browser run of the native-first ordering and Chromium tab-id re-check; control of installed native players and other browsers.
