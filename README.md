# Jumbox Build Bridge

**Develop on Windows. Build iOS on your Mac.**

Keep your main workspace on Windows. The CLI sends a project snapshot or exported Xcode project to a worker on your own Mac. The worker runs the build and can sign and upload to TestFlight when explicitly configured. The Mac still needs Xcode, signing material for signed builds, and room for snapshots, caches and archives.

[Website](https://buildbridge.jumboxstudio.com/) · [Beta downloads](https://github.com/jumadi59/JumboxBuildBridgeReleases/releases) · [Quickstart](docs/BETA.md) · [Contribute](CONTRIBUTING.md)

## Try the beta

Download the matching Windows x64 CLI and Apple Silicon macOS worker from the [release repository](https://github.com/jumadi59/JumboxBuildBridgeReleases/releases). Verify both ZIPs against the published SHA256SUMS. Read the [release notes](docs/BETA-NOTES.md) for signing and notarization limitations. The desktop app is available here as source.

Follow the [pairing and build guide](docs/BETA.md) on a trusted network. A paired client can send code that runs on the worker. Keep the worker off the public internet and use only trusted projects.

For Unity iOS, Windows exports the Xcode project. Flutter and Kotlin Multiplatform have separate adapters and require their own toolchains. See the [example manifests](configs/examples/).

## Start developing

With Git and [rustup](https://rustup.rs/) installed, run these commands for a local check. They require no worker, Apple account or upload.

```sh
git clone https://github.com/jumadi59/BuildBridge.git
cd BuildBridge
cargo test --locked -p jbb-core
cargo run --locked -p jbb-cli -- validate configs/examples/native-ios.yaml
```

| Component | Source |
| --- | --- |
| Command-line client and worker | [jbb](apps/cli/) and [jbb-agent](apps/agent/) |
| Desktop monitoring and pairing | [Tauri and React app](apps/desktop/README.md) |
| Protocol, adapters and job execution | [Rust crates](crates/) and [HTTP API](api/openapi.yaml) |
| Mock tools and integration tests | [Tools](tools/) and [tests](tests/integration/) |
| Local packaging on Apple Silicon | [Mac build guide](docs/LOCAL-BETA.md) |

## Contribute

Start with a [bug report or feature proposal](https://github.com/jumadi59/BuildBridge/issues/new/choose), improve the docs, or submit a pull request from your fork. The [contribution guide](CONTRIBUTING.md) covers setup, testing and review. Report security issues [privately](SECURITY.md).

Released under the [MIT license](LICENSE) by Jumbox Studio.
