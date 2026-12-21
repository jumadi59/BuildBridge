# Build Bridge beta · Quickstart

Use a Windows x64 PC and your own Apple Silicon Mac on a trusted network. Use the matching Windows CLI and macOS ARM64 worker ZIPs from the same GitHub prerelease.

## Install

1. Compare each archive with SHA256SUMS from that release before extracting. In PowerShell use `Get-FileHash -Algorithm SHA256 <archive>`. On macOS use `shasum -a 256 <archive>`. Stop if the digest differs.
2. Extract the Windows ZIP into a new folder. Open PowerShell there and run `.\jbb.exe --version` and `.\jbb.exe --help`. Add that folder to your user PATH for the following commands.
3. On the Mac install full Xcode compatible with your macOS version and iOS target, install its command line tools, open Xcode and accept its license. Verify `xcodebuild -version`. Leave space for SDKs, snapshots, caches and archives.
4. Extract the Mac ZIP with Archive Utility. This workflow does not provide Developer ID signing or notarization. A linker ad hoc signature is not Apple distribution approval. If macOS blocks execution, stop and request a signed, notarized build. Do not bypass Gatekeeper. If permitted, run `./jbb-agent --version` and `./jbb-agent --help` from the extracted folder.

## Pair over HTTPS

Substitute all angle-bracket placeholders locally. Use a private LAN address on the Mac and a DNS name resolving to that address from Windows. Restrict the firewall to your PC. Never forward this port to the internet. Pair only with your own devices. A paired client can submit code to execute on the Mac.

On the Mac, check network mode and trust only the current, verified private network. Start the worker as your normal user and leave it running.

```sh
./jbb-agent mode status
./jbb-agent mode trust add --name home
./jbb-agent run --listen <private-mac-address>:7878 --tls-san <mac-hostname> --adapter native-ios
```

In a second Mac terminal in the same folder run `./jbb-agent pair-code create --name windows-dev`. Read the CA fingerprint and short-lived, single-use code directly from that Mac. Do not post them in logs, chat or tickets. On Windows, in a private PowerShell session, use the matching hostname. Avoid persisting the pairing code in shell history.

```powershell
jbb --url https://<mac-hostname>:7878 worker pair --name mac --fingerprint <mac-ca-sha256> --code <one-time-code>
jbb --profile mac worker status
jbb --profile mac worker doctor
```

## Validate and build without uploading

From the extracted CLI folder run `jbb validate examples/native-ios.yaml`. This checks syntax and configuration offline. The sample contains no app. For a real native iOS app copy that example to the project root as `buildbridge.yaml`. Replace the project ID, bundle ID, Xcode entry, shared scheme, version and signing profile. Configure the team, certificates, provisioning and keychain on the Mac. Never put keys in the manifest or project snapshot. Check excluded files before sending source.

From your project root run:

```powershell
jbb validate
jbb --profile mac build --deploy none --wait
```

Only run the second command when ready to send your own project to your Mac. Upload is separate and requires Apple Developer Program membership, App Store Connect access, an app record, a configured signing profile, Transporter and a currently accepted Xcode and SDK. No upload is needed for this check.

## Troubleshooting

- Connection refused: check the private hostname, firewall, port, agent output and `./jbb-agent mode status`. Travel mode binds to loopback. If network detection fails, stay on loopback until the trusted network can be verified.
- Expired code: issue a fresh code. Fingerprint or TLS mismatch: stop and verify the Mac and certificate names in person. Never disable TLS.
- Validation fails: check that the manifest matches your framework. The Unity client exports Xcode on Windows. Flutter and Kotlin Multiplatform need their own SDK or JDK setup on the Mac.
- Doctor or signing fails: check the selected Xcode, license, free disk, shared scheme, provisioning and unlocked keychain. Keep signing material on the Mac.
