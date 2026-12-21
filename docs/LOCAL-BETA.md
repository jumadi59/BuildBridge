# Local macOS worker build

Use an Apple Silicon Mac, a native ARM64 terminal, Apple command line developer tools, CMake, Git, rustup and ARM64 Node.js 22 or newer. Full Xcode is needed to build iOS apps.

From a clean checkout with committed changes, run without sudo.

```sh
bash scripts/macos/build-beta.sh
```

The script builds HEAD with the pinned Rust toolchain in a temporary directory. It downloads dependencies, extracts the ZIP, checks the worker, validates the example manifests and tests HTTPS pairing against a mock worker on loopback. Find the worker ZIP and checksum in `dist/`. It does not publish, install, notarize or sign with Developer ID.

To check the official beta from a trusted checkout, run `sh scripts/macos/jbb-update.sh --check`. This downloads and checks the public release without restarting the worker. Running the updater without flags installs that release and may restart the worker.
