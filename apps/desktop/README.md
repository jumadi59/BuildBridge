# Jumbox Build Bridge Desktop

Tauri 2 and React. This is a separate Cargo project that shares the typed client and local worker profiles with the CLI. The desktop UI monitors workers, runs diagnostics, inspects jobs, downloads artifacts, pairs devices and manages worker storage. Submit builds from the CLI with `jbb build`.

## Development

From this folder, run `npm ci`, then:

- `npm run tauri -- dev` starts the native shell. It can contact your selected worker. `npm run dev` alone starts Vite without Tauri IPC.
- `npm run build` typechecks and builds the frontend.
- `npm test` runs Vitest. `npm run test:ui` tests the built bundle with mocked IPC at 800 × 520 and 1100 × 760. It uses installed Chrome by default. Set BROWSER_CHANNEL to msedge to use Edge. Optional JBB_SHOTS selects an existing screenshot directory.
- `cargo test --locked --release --manifest-path src-tauri/Cargo.toml` tests the native wrapper.
- `npm run tauri -- build --no-bundle` builds the native executable without an installer.

## Branding

The product mark in public/build-bridge.svg matches the landing page. The launcher files in src-tauri/icons are generated from the 1024 × 1024 PNG rendering of that SVG. When updating the logo, run `npm run tauri -- icon src-tauri/icons/source.png --output <temporary-directory>` and copy only the desktop PNG, ICO and ICNS outputs back to the icons folder. The Inter font and its license are served locally.

## Boundaries

The UI uses the typed commands in src-tauri/src/lib.rs. No shell, file system or HTTP plugin access is granted to the UI. Network discovery starts when the user selects Find on network. Testing the mocked UI does not verify a real worker, Apple signing, the macOS launcher, or installer behavior.
