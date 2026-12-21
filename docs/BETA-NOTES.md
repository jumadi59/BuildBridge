# Jumbox Build Bridge 0.1.0-beta.1

Preview of the Windows x64 CLI and Apple Silicon macOS worker for self-hosted iOS builds. Pair over HTTPS, validate a manifest, then request a build on your own Mac. TestFlight is opt-in.

- Use matching versions. Verify the ZIPs with SHA256SUMS and read BETA.md before pairing.
- The Windows CLI and macOS worker are separate command-line programs. Desktop apps, Intel Macs and Windows ARM64 packages are outside this beta.
- The release process does not perform Authenticode or Developer ID signing or Apple notarization. Stop if OS policy prevents execution.
- A configuration check or loopback test does not verify Xcode signing, cross-device networking or Apple distribution. No guarantee of TestFlight processing or tester delivery.
