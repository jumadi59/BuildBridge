---
name: jumbox-build-bridge
description: Use Jumbox Build Bridge (jbb and jbb-agent) to validate buildbridge.yaml locally, diagnose worker and job failures, or perform authorized remote builds. Use for Bridge workflows with macOS iOS workers and Windows Android workers.
---

# Jumbox Build Bridge

## Start locally

Identify the application workspace and the intended manifest. Distinguish the app from the BuildBridge source checkout. If the task is validation only, stay offline and stop after reporting the result.

Check `jbb --version` and the installed command's `--help`. In the application directory, run `jbb validate` for the default manifest or `jbb validate <manifest>` for a specific file. Review framework, target platform, project entry, signing references, exclusions and deployment settings. A valid manifest does not prove that a worker can sign or build the app.

For a local smoke test in the BuildBridge checkout, run:

```sh
cargo run --locked -p jbb-cli -- validate configs/examples/native-ios.yaml
```

Use the [public examples](https://github.com/jumadi59/BuildBridge/tree/main/configs/examples) as templates. They contain no application source. For an extracted beta, run `jbb validate examples/native-ios.yaml` from the CLI package directory.

## Diagnose an authorized worker

Use the [beta quickstart](https://github.com/jumadi59/BuildBridge/blob/main/docs/BETA.md) for pairing and prerequisites. Confirm the intended profile before contacting a worker. Keep pairing codes and credentials out of chat, verify the CA fingerprint on the Mac, and stop on a TLS mismatch.

- Check connectivity with `jbb --profile <profile> worker status` and prerequisites with `jbb --profile <profile> worker doctor`.
- For an existing job, start with `jbb --profile <profile> jobs show <job-id>`. Inspect relevant output from `jbb --profile <profile> logs <job-id>` only if needed. Redact credentials, identifiers, local paths and hostnames.
- Do not change trust settings, permissions, signing profiles or startup registration to work around a failure.

## Separate building from distribution

A build transfers a project snapshot or export to the worker and executes code there. Confirm authorization for the project and destination, review the files to be sent, and exclude credentials and private data. For an authorized build without upload, run `jbb --profile <profile> build --deploy none --wait` from the app root. Do not flush an offline queue as part of diagnosis.

For Unity iOS, distinguish client-side Xcode export from the optional two-worker chain. The chain needs authorization for both destinations. Flutter and Kotlin Multiplatform use their own toolchains. The Mac handles Xcode archive and signing. A Windows Android build produces an AAB or APK without publishing to Google Play.

Treat TestFlight upload, group distribution and App Store review as separate decisions. Verify the authorized app, version, build and destination before acting. If an upload outcome is unclear, check existing job and deployment status before retrying. Never infer permission to confirm a release from a build request.

Report only verified stages. Distinguish local validation, artifacts, upload acceptance, Apple processing, group availability, device installation and release.
