//! Test double for the `flutter` CLI and for `pod install`. It validates the argument
//! vectors strictly and writes the files the real tools would, so the adapter's wiring
//! can be tested without Flutter or CocoaPods. It is NOT Flutter.
//!
//! * `install` (as `pod`): needs `Podfile` in the working directory, writes `Pods/Manifest.lock`.
//! * `pub get`: needs `pubspec.yaml`; mode file `FakeFlutterMode.txt` may say `pubfail` or `lockchange`.
//! * `build ios --config-only ...`: strict flags; writes `ios/Flutter/Generated.xcconfig`; modes
//!   `buildfail` and `nopods` (skip the CocoaPods install Flutter normally does).

use std::path::Path;
use std::process::ExitCode;

fn fail(msg: &str) -> ExitCode {
    eprintln!("fake-flutter: {msg}");
    ExitCode::from(2)
}

fn mode() -> String {
    std::fs::read_to_string("FakeFlutterMode.txt")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["install"] => {
            if !Path::new("Podfile").is_file() {
                return fail("pod install needs a Podfile in the working directory");
            }
            println!("Installing fake pods");
            if std::fs::create_dir_all("Pods")
                .and_then(|()| std::fs::write("Pods/Manifest.lock", "PODFILE CHECKSUM: fake\n"))
                .is_err()
            {
                return fail("cannot write Pods");
            }
            ExitCode::SUCCESS
        }
        ["pub", "get"] => {
            if !Path::new("pubspec.yaml").is_file() {
                return fail("no pubspec.yaml in the working directory");
            }
            println!("Resolving dependencies... (fake)");
            match mode().as_str() {
                "pubfail" => {
                    eprintln!("Because fixture depends on missing_pkg any version, version solving failed.");
                    return ExitCode::from(1);
                }
                "lockchange" => {
                    let _ = std::fs::write("pubspec.lock", "# rewritten by pub get\n");
                }
                _ => {}
            }
            ExitCode::SUCCESS
        }
        ["build", "ios", rest @ ..] => build_ios(rest),
        other => fail(&format!("unsupported command: {other:?}")),
    }
}

fn build_ios(rest: &[&str]) -> ExitCode {
    let (mut config_only, mut mode_flag, mut name, mut number, mut flavor) = (false, None, None, None, None);
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            "--config-only" => config_only = true,
            f @ ("--release" | "--debug") => mode_flag = Some(f),
            f @ ("--build-name" | "--build-number" | "--flavor") => {
                let Some(v) = rest.get(i + 1) else {
                    return fail(&format!("{f} needs a value"));
                };
                match f {
                    "--build-name" => name = Some(*v),
                    "--build-number" => number = Some(*v),
                    _ => flavor = Some(*v),
                }
                i += 1;
            }
            other => return fail(&format!("unexpected argument {other}")),
        }
        i += 1;
    }
    if !config_only {
        return fail("the adapter must use --config-only");
    }
    let (Some(_), Some(name), Some(number)) = (mode_flag, name, number) else {
        return fail("--release/--debug, --build-name and --build-number are required");
    };
    if number.parse::<u64>().is_err() {
        return fail("--build-number must be an integer");
    }
    if !Path::new("pubspec.yaml").is_file() || !Path::new("ios").is_dir() {
        return fail("run from a Flutter project with an ios/ directory");
    }
    let m = mode();
    if m == "buildfail" {
        eprintln!("Error: fake flutter build failure");
        return ExitCode::from(1);
    }
    let xc = format!(
        "FLUTTER_BUILD_NAME={name}\nFLUTTER_BUILD_NUMBER={number}\nFLUTTER_FLAVOR={}\n",
        flavor.unwrap_or("")
    );
    if std::fs::create_dir_all("ios/Flutter")
        .and_then(|()| std::fs::write("ios/Flutter/Generated.xcconfig", &xc))
        .is_err()
    {
        return fail("cannot write Generated.xcconfig");
    }
    if Path::new("ios/Podfile").is_file() && m != "nopods" {
        let _ = std::fs::create_dir_all("ios/Pods");
        let _ = std::fs::write("ios/Pods/Manifest.lock", "PODFILE CHECKSUM: fake\n");
    }
    println!("Generated ios/Flutter/Generated.xcconfig (fake)\n{xc}");
    ExitCode::SUCCESS
}
