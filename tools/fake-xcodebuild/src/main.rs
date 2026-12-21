//! A stand-in for `xcodebuild`, used only by tests on machines without Xcode.
//!
//! It is deliberately strict: any argument the real command line from the design
//! document would not contain makes it exit 64, so the adapter's argv builder is
//! checked end to end. It produces a structurally faithful `.xcarchive` and an
//! `.ipa` (Info.plist, `_CodeSignature`, `embedded.mobileprovision`), but the
//! "binary" is a dummy file: nothing here is compiled or signed.
//!
//! Special schemes: `FailScheme` exits 65 like a compile error, `SlowScheme`
//! keeps logging for 60 s (cancellation tests), `NoIpaScheme` exports without
//! writing an IPA.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

fn usage(msg: &str) -> ExitCode {
    eprintln!("xcodebuild: error: {msg}");
    ExitCode::from(64)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("-version") if args.len() == 1 => {
            println!("Xcode 16.2\nBuild version 16C5032a");
            ExitCode::SUCCESS
        }
        Some("-exportArchive") => export(&args),
        Some(_) => archive(&args),
        None => usage("no arguments"),
    }
}

/// Parses `-flag value` pairs plus the bare `archive` action and `KEY=VALUE` settings.
struct Parsed {
    flags: BTreeMap<String, String>,
    settings: BTreeMap<String, String>,
    archive_action: bool,
}

fn parse(args: &[String], allowed: &[&str]) -> Result<Parsed, String> {
    let mut p = Parsed {
        flags: BTreeMap::new(),
        settings: BTreeMap::new(),
        archive_action: false,
    };
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "archive" {
            p.archive_action = true;
        } else if let Some((k, v)) = a.split_once('=') {
            if !matches!(
                k,
                "MARKETING_VERSION" | "CURRENT_PROJECT_VERSION" | "DEVELOPMENT_TEAM" | "CODE_SIGN_STYLE"
            ) {
                return Err(format!("unexpected build setting `{k}`"));
            }
            p.settings.insert(k.to_string(), v.to_string());
        } else if a == "-allowProvisioningUpdates" {
            // Boolean option: takes no value.
            p.flags.insert(a.clone(), "true".into());
        } else if a.starts_with('-') {
            if !allowed.contains(&a.as_str()) {
                return Err(format!("unexpected option `{a}`"));
            }
            let v = args.get(i + 1).ok_or_else(|| format!("option `{a}` needs a value"))?;
            if v.starts_with('-') {
                return Err(format!("value of `{a}` looks like an option: `{v}`"));
            }
            if p.flags.insert(a.clone(), v.clone()).is_some() {
                return Err(format!("option `{a}` given twice"));
            }
            i += 1;
        } else {
            return Err(format!("unexpected argument `{a}`"));
        }
        i += 1;
    }
    Ok(p)
}

fn log(line: &str) {
    println!("{line}");
    let _ = std::io::stdout().flush();
}

fn archive(args: &[String]) -> ExitCode {
    let allowed = [
        "-project",
        "-workspace",
        "-scheme",
        "-configuration",
        "-destination",
        "-derivedDataPath",
        "-archivePath",
        "-authenticationKeyPath",
        "-authenticationKeyID",
        "-authenticationKeyIssuerID",
    ];
    let p = match parse(args, &allowed) {
        Ok(p) => p,
        Err(e) => return usage(&e),
    };
    if !p.archive_action {
        return usage("missing the `archive` action");
    }
    if let Err(e) = check_auth(&p) {
        return usage(&e);
    }
    // What a Run Script phase (e.g. Gradle) would inherit: shown so tests can assert on it.
    for key in ["JAVA_HOME", "GRADLE_USER_HOME", "ANDROID_HOME", "GRADLE_OPTS"] {
        if let Ok(v) = std::env::var(key) {
            log(&format!("env {key}={v}"));
        }
    }
    if let Ok(v) = std::env::var("PATH") {
        log(&format!("env PATH={v}"));
    }
    if p.flags.contains_key("-project") == p.flags.contains_key("-workspace") {
        return usage("exactly one of -project / -workspace is required");
    }
    let entry = p
        .flags
        .get("-project")
        .or_else(|| p.flags.get("-workspace"))
        .cloned()
        .unwrap_or_default();
    let (Some(scheme), Some(config), Some(dest), Some(derived), Some(archive_path)) = (
        p.flags.get("-scheme"),
        p.flags.get("-configuration"),
        p.flags.get("-destination"),
        p.flags.get("-derivedDataPath"),
        p.flags.get("-archivePath"),
    ) else {
        return usage("missing a required option");
    };
    let base = config.split_once('-').map_or(config.as_str(), |(b, _)| b);
    if !matches!(base, "Debug" | "Release") {
        return usage("-configuration must be Debug or Release (optionally `-<flavor>`)");
    }
    if dest != "generic/platform=iOS" {
        return usage("-destination must be generic/platform=iOS");
    }
    let (Some(version), Some(build)) = (
        p.settings.get("MARKETING_VERSION"),
        p.settings.get("CURRENT_PROJECT_VERSION"),
    ) else {
        return usage("MARKETING_VERSION and CURRENT_PROJECT_VERSION are required");
    };
    if let Some(t) = p.settings.get("DEVELOPMENT_TEAM")
        && !(t.len() == 10 && t.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
    {
        return usage("DEVELOPMENT_TEAM must be 10 uppercase letters/digits");
    }
    if p.settings.get("CODE_SIGN_STYLE").is_some_and(|s| s != "Automatic") {
        return usage("CODE_SIGN_STYLE must be Automatic");
    }
    if !Path::new(&entry).exists() {
        eprintln!("xcodebuild: error: '{entry}' does not exist.");
        return ExitCode::from(66);
    }

    log(&format!("fake-xcodebuild pid={}", std::process::id()));
    log(&format!("Command line invocation: xcodebuild -scheme {scheme} archive"));
    for key in ["DEVELOPMENT_TEAM", "CODE_SIGN_STYLE"] {
        if let Some(v) = p.settings.get(key) {
            log(&format!("setting {key}={v}"));
        }
    }
    log(&format!(
        "User defaults from command line: MARKETING_VERSION = {version}"
    ));
    match scheme.as_str() {
        "FailScheme" => {
            log("CompileSwift normal arm64 Sources/main.swift");
            eprintln!("Sources/main.swift:3:5: error: cannot find 'undefinedSymbol' in scope");
            log("** ARCHIVE FAILED **");
            return ExitCode::from(65);
        }
        "SlowScheme" => {
            for i in 0..60 {
                log(&format!("CompileSwift normal arm64 File{i}.swift"));
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        _ => {}
    }

    // Bundle id comes from the (fixture) project file, like the real build setting.
    let pbx = Path::new(&entry).join("project.pbxproj");
    let bundle_id = std::fs::read_to_string(&pbx)
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                l.trim()
                    .strip_prefix("PRODUCT_BUNDLE_IDENTIFIER = ")
                    .map(|v| v.trim_end_matches(';').trim().to_string())
            })
        })
        .unwrap_or_else(|| "com.example.unknown".into());

    match write_archive(
        Path::new(archive_path),
        Path::new(derived),
        scheme,
        &bundle_id,
        version,
        build,
    ) {
        Ok(()) => {
            log("** ARCHIVE SUCCEEDED **");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("xcodebuild: error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn plist_file(path: &Path, entries: &[(&str, &str)]) -> Result<(), String> {
    let mut d = plist::Dictionary::new();
    for (k, v) in entries {
        d.insert((*k).into(), (*v).into());
    }
    plist::Value::Dictionary(d).to_file_xml(path).map_err(|e| e.to_string())
}

fn write_archive(
    archive: &Path,
    derived: &Path,
    scheme: &str,
    bundle: &str,
    version: &str,
    build: &str,
) -> Result<(), String> {
    let io = |e: std::io::Error| e.to_string();
    std::fs::create_dir_all(derived).map_err(io)?;
    let app = archive.join("Products/Applications").join(format!("{scheme}.app"));
    std::fs::create_dir_all(&app).map_err(io)?;
    plist_file(
        &app.join("Info.plist"),
        &[
            ("CFBundleIdentifier", bundle),
            ("CFBundleShortVersionString", version),
            ("CFBundleVersion", build),
            ("CFBundleExecutable", scheme),
        ],
    )?;
    std::fs::write(app.join(scheme), b"fake mach-o").map_err(io)?;
    let dwarf = archive
        .join("dSYMs")
        .join(format!("{scheme}.app.dSYM/Contents/Resources/DWARF"));
    std::fs::create_dir_all(&dwarf).map_err(io)?;
    std::fs::write(dwarf.join(scheme), b"fake dwarf").map_err(io)?;
    plist_file(
        &archive.join("Info.plist"),
        &[("Name", scheme), ("SchemeName", scheme), ("ArchiveVersion", "2")],
    )
}

fn export(args: &[String]) -> ExitCode {
    let p = match parse(
        &args[1..],
        &[
            "-archivePath",
            "-exportPath",
            "-exportOptionsPlist",
            "-authenticationKeyPath",
            "-authenticationKeyID",
            "-authenticationKeyIssuerID",
        ],
    ) {
        Ok(p) => p,
        Err(e) => return usage(&e),
    };
    if p.archive_action || !p.settings.is_empty() {
        return usage("unexpected archive arguments in an export");
    }
    let (Some(archive), Some(out), Some(options)) = (
        p.flags.get("-archivePath"),
        p.flags.get("-exportPath"),
        p.flags.get("-exportOptionsPlist"),
    ) else {
        return usage("missing a required option");
    };
    let opts = match plist::Value::from_file(options) {
        Ok(v) => v,
        Err(e) => return usage(&format!("cannot read export options: {e}")),
    };
    let d = opts.as_dictionary().cloned().unwrap_or_default();
    if d.get("method").and_then(|v| v.as_string()) != Some("app-store-connect")
        || d.get("destination").and_then(|v| v.as_string()) != Some("export")
        || d.get("manageAppVersionAndBuildNumber").and_then(|v| v.as_boolean()) != Some(false)
    {
        return usage("export options must use app-store-connect / export / manageAppVersionAndBuildNumber=false");
    }
    if let Err(e) = check_auth(&p) {
        return usage(&e);
    }
    if let Some(t) = d.get("teamID").and_then(|v| v.as_string()) {
        log(&format!("export teamID={t}"));
    }
    log("Exporting archive...");
    let apps = PathBuf::from(archive).join("Products/Applications");
    let Some(app) = std::fs::read_dir(&apps).ok().and_then(|mut rd| {
        rd.find_map(|e| {
            e.ok()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "app"))
        })
    }) else {
        eprintln!("xcodebuild: error: no application found in archive");
        return ExitCode::from(70);
    };
    let name = app
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name == "NoIpaScheme" {
        let _ = std::fs::create_dir_all(out);
        log("** EXPORT SUCCEEDED **");
        return ExitCode::SUCCESS;
    }
    match write_ipa(&app, Path::new(out), &name) {
        Ok(()) => {
            log("** EXPORT SUCCEEDED **");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("xcodebuild: error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn write_ipa(app: &Path, out: &Path, name: &str) -> Result<(), String> {
    let io = |e: std::io::Error| e.to_string();
    std::fs::create_dir_all(out).map_err(io)?;
    let mut zip = zip::ZipWriter::new(std::fs::File::create(out.join(format!("{name}.ipa"))).map_err(io)?);
    let opts = zip::write::SimpleFileOptions::default();
    let prefix = format!("Payload/{name}.app");
    let mut add = |path: String, data: &[u8]| -> Result<(), String> {
        zip.start_file(path, opts).map_err(|e| e.to_string())?;
        zip.write_all(data).map_err(|e| e.to_string())
    };
    add(
        format!("{prefix}/Info.plist"),
        &std::fs::read(app.join("Info.plist")).map_err(io)?,
    )?;
    add(format!("{prefix}/{name}"), &std::fs::read(app.join(name)).map_err(io)?)?;
    add(format!("{prefix}/_CodeSignature/CodeResources"), b"fake signature")?;
    add(format!("{prefix}/embedded.mobileprovision"), b"fake profile")?;
    zip.finish().map_err(|e| e.to_string())?;
    Ok(())
}

/// Automatic signing with an API key: the three `-authenticationKey*` options
/// must come together with `-allowProvisioningUpdates`, and the key file must exist.
fn check_auth(p: &Parsed) -> Result<(), String> {
    let path = p.flags.get("-authenticationKeyPath");
    let id = p.flags.get("-authenticationKeyID");
    let issuer = p.flags.get("-authenticationKeyIssuerID");
    if path.is_none() && id.is_none() && issuer.is_none() && !p.flags.contains_key("-allowProvisioningUpdates") {
        return Ok(());
    }
    let (Some(path), Some(id), Some(_)) = (path, id, issuer) else {
        return Err("the -authenticationKey* options must be given together".into());
    };
    if !p.flags.contains_key("-allowProvisioningUpdates") {
        return Err("-authenticationKey* needs -allowProvisioningUpdates".into());
    }
    if !Path::new(path).is_file() {
        return Err(format!("authentication key file not found: {path}"));
    }
    log(&format!("fake-xcodebuild: authenticating with API key {id}"));
    Ok(())
}
