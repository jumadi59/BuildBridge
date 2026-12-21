# Contributing to Jumbox Build Bridge

You can improve the docs, reproduce a bug, add a test or change the code. A Windows PC or Mac is enough for many changes. The core tests and desktop UI tests work without a paired worker, Apple credentials or Xcode signing.

## Start with a small change

1. Search the existing issues. For a bug, describe what you expected, what happened and the smallest steps that reproduce it. Include the affected component, version, OS and CPU architecture.
2. Discuss changes to the wire protocol, database migrations, signing or worker permissions with a maintainer before implementing them.
3. [Fork BuildBridge](https://github.com/jumadi59/BuildBridge/fork) and replace YOUR-USERNAME below with your GitHub username.

```sh
git clone https://github.com/YOUR-USERNAME/BuildBridge.git
cd BuildBridge
git remote add upstream https://github.com/jumadi59/BuildBridge.git
git fetch upstream
git switch -c fix/manifest-validation upstream/main
```

Choose a branch name that describes your change. Check your Git author email before committing. Use your GitHub no-reply address if you want to keep your personal address private.

## Run a local check

Install [rustup](https://rustup.rs/) and Git. The repository pins Rust and its components in [rust-toolchain.toml](rust-toolchain.toml). On Windows, use the MSVC toolchain with Visual Studio C++ Build Tools and the Windows SDK. The Windows release build also uses NASM. On macOS, install the Xcode Command Line Tools.

From the repository root, start with the core tests.

```sh
cargo test --locked -p jbb-core
```

For Rust changes, run the tests for the package you edited. Find its package name in the corresponding `Cargo.toml`. For changes that affect multiple crates, run the workspace checks.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

The [desktop app](apps/desktop/README.md) has a separate Tauri project. For frontend changes, use Node.js and npm and run these commands from the repository root in a fresh checkout.

```sh
cd apps/desktop
npm ci
npm run typecheck
npm test
npm run build
npm run test:ui
```

The UI smoke test uses a built frontend, mocked IPC and an installed Chrome browser. The native app can contact the selected worker. Use an isolated test profile if you need to run it.

## Protect user data

- Use synthetic projects and the mock adapter for routine tests. Start with [example manifests](configs/examples/). Keep test workers on loopback and use a disposable data directory.
- Keep credentials, signing material, pairing codes, worker databases and generated builds out of commits. Remove personal paths, hostnames, addresses, project identifiers and account details from screenshots and logs.
- For a suspected vulnerability or exposed credential, use [private reporting](SECURITY.md). Avoid posting exploit details or secrets in an issue or pull request. Revoke any exposed credential you control.

## Open a pull request

Review the staged changes with `git diff --cached` and `git diff --cached --check`. Push your branch to your fork with `git push -u origin HEAD` and open a pull request against `jumadi59/BuildBridge:main`. Keep unrelated changes separate.

Include the problem, the change and how to verify it. Add a regression test for a bug fix where practical. List the commands you ran, their results and any platforms you could not test. Distinguish mock tests from real-device checks. For UI changes, include a sanitized screenshot when it helps reviewers.

Contributions are covered by the repository's [MIT license](LICENSE).
